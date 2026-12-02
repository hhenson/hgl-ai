// The console's theme: System follows the OS, Light and Dark are explicit choices.
// The chosen preference is kept in localStorage; `public/assets/theme-v1.js` applies it
// before first paint, and this module keeps it current (docs/owner.md §3).

import { createContext, useContext, useEffect, useState, type ReactNode } from "react";

export type ThemePreference = "system" | "light" | "dark";
export type ResolvedTheme = "light" | "dark";

export const THEME_KEY = "hgl.theme";
const DARK_QUERY = "(prefers-color-scheme: dark)";

export function normalizePreference(value: string | null | undefined): ThemePreference {
  return value === "light" || value === "dark" ? value : "system";
}

export function resolveTheme(preference: ThemePreference, systemDark: boolean): ResolvedTheme {
  return preference === "system" ? (systemDark ? "dark" : "light") : preference;
}

type Readable = Pick<Storage, "getItem">;

/** The stored preference; an unreadable or unknown value means System. */
export function readPreference(storage?: Readable): ThemePreference {
  try {
    return normalizePreference(storage?.getItem(THEME_KEY));
  } catch {
    return "system";
  }
}

type Writable = Pick<Storage, "setItem">;

export function writePreference(preference: ThemePreference, storage?: Writable): void {
  try {
    storage?.setItem(THEME_KEY, preference);
  } catch {
    // Private browsing and a full quota: the choice still holds for this page.
  }
}

interface Root {
  dataset: { [key: string]: string | undefined };
}

/** Stamp the resolved theme on the root element; the CSS tokens follow `data-theme`. */
export function applyTheme(theme: ResolvedTheme, root?: Root): void {
  const target = root ?? document.documentElement;
  target.dataset.theme = theme;
}

function systemPrefersDark(): boolean {
  return typeof window !== "undefined" && typeof window.matchMedia === "function"
    ? window.matchMedia(DARK_QUERY).matches
    : false;
}

function browserStorage(): Storage | undefined {
  try {
    return typeof localStorage === "undefined" ? undefined : localStorage;
  } catch {
    // A browser that refuses storage access (some privacy modes) is simply System.
    return undefined;
  }
}

export interface ThemeState {
  preference: ThemePreference;
  theme: ResolvedTheme;
  setPreference: (preference: ThemePreference) => void;
}

const ThemeContext = createContext<ThemeState>({
  preference: "system",
  theme: "light",
  setPreference: () => {},
});

export function ThemeProvider({ children }: { children: ReactNode }) {
  const [preference, setPreferenceState] = useState<ThemePreference>(() =>
    readPreference(browserStorage()),
  );
  const [dark, setDark] = useState(systemPrefersDark);

  // System follows the OS while the page is open; an explicit choice does not.
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const media = window.matchMedia(DARK_QUERY);
    const onChange = () => setDark(media.matches);
    onChange();
    media.addEventListener?.("change", onChange);
    return () => media.removeEventListener?.("change", onChange);
  }, []);

  const theme = resolveTheme(preference, dark);
  useEffect(() => {
    applyTheme(theme);
  }, [theme]);

  const setPreference = (value: ThemePreference) => {
    setPreferenceState(value);
    writePreference(value, browserStorage());
  };

  return (
    <ThemeContext.Provider value={{ preference, theme, setPreference }}>
      {children}
    </ThemeContext.Provider>
  );
}

export function useTheme(): ThemeState {
  return useContext(ThemeContext);
}
