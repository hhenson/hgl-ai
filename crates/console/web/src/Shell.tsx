// The console's shell: sidebar navigation, breadcrumb bar, theme choice and the
// account. On a narrow screen the sidebar becomes a drawer; the page keeps its
// landmarks and skip link either way. New sections join the nav as their phases land.

import { useEffect, useRef, useState, type ReactNode } from "react";
import { Link } from "./navigation";
import { normalizePreference, useTheme } from "./theme";

export interface RouteInfo {
  section: string;
  title: string;
}

const ROUTES: Record<string, RouteInfo> = {
  "/": { section: "Overview", title: "Overview" },
  "/status": { section: "Owner", title: "Status" },
  "/questions": { section: "Owner", title: "Questions" },
  "/conversations": { section: "Owner", title: "Conversations" },
  "/decisions": { section: "Operations", title: "Controller log" },
  "/runbook": { section: "Operations", title: "Runbook" },
  "/screen-rules": { section: "Operations", title: "Screen rules" },
  "/schedules": { section: "Operations", title: "Schedules" },
  "/turns": { section: "Operations", title: "Agent activity" },
  "/telemetry": { section: "Operations", title: "Telemetry" },
};

/** The topbar's section and page name for a path. */
export function routeInfo(path: string): RouteInfo {
  if (path.startsWith("/t/")) return { section: "Owner", title: "Thread" };
  if (path.startsWith("/turns/")) return { section: "Operations", title: "Agent turn" };
  return ROUTES[path] ?? { section: "Console", title: "Not found" };
}

interface NavItem {
  href: string;
  label: string;
  count?: number | null;
}

interface NavSection {
  title: string;
  items: NavItem[];
}

function isActive(href: string, path: string): boolean {
  if (href === "/") return path === "/";
  if (href === "/conversations" && path.startsWith("/t/")) return true;
  return path === href || path.startsWith(`${href}/`);
}

/** The breakpoint at which the drawer becomes the fixed sidebar (index.css). */
export const DESKTOP_QUERY = "(min-width: 1024px)";

function ThemeSelect() {
  const { preference, setPreference } = useTheme();
  return (
    <label className="theme-select">
      <span className="sr-only">Theme</span>
      <select
        aria-label="Theme"
        value={preference}
        onChange={(event) => setPreference(normalizePreference(event.currentTarget.value))}
      >
        <option value="system">System</option>
        <option value="light">Light</option>
        <option value="dark">Dark</option>
      </select>
    </label>
  );
}

export function Shell({ path, user, csrf, openCount, children }: {
  path: string;
  user?: string;
  csrf?: string;
  openCount?: number | null;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const menu = useRef<HTMLButtonElement>(null);
  const sidebar = useRef<HTMLElement>(null);
  const info = routeInfo(path);

  // A route change closes the drawer; the destination is then in view.
  useEffect(() => {
    setOpen(false);
  }, [path]);

  // Widening past the breakpoint removes the drawer's close controls: close it so
  // the scroll lock is released rather than leaving an unreachable open drawer.
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const desktop = window.matchMedia(DESKTOP_QUERY);
    const onChange = () => {
      if (desktop.matches) setOpen(false);
    };
    onChange();
    desktop.addEventListener?.("change", onChange);
    return () => desktop.removeEventListener?.("change", onChange);
  }, []);

  useEffect(() => {
    if (!open) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setOpen(false);
        menu.current?.focus();
        return;
      }
      // The open drawer holds focus: Tab cycles inside it, so the reader cannot
      // wander into the page behind the backdrop.
      if (event.key !== "Tab") return;
      const box = sidebar.current;
      if (!box) return;
      const nodes = Array.from(
        box.querySelectorAll<HTMLElement>(
          'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
        ),
      );
      if (!nodes.length) return;
      const first = nodes[0];
      const last = nodes[nodes.length - 1];
      const active = document.activeElement;
      if (event.shiftKey && (active === first || !box.contains(active))) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && (active === last || !box.contains(active))) {
        event.preventDefault();
        first.focus();
      }
    };
    document.addEventListener("keydown", onKey);
    document.body.classList.add("drawer-open");
    sidebar.current?.querySelector<HTMLElement>("a, button")?.focus();
    return () => {
      document.removeEventListener("keydown", onKey);
      document.body.classList.remove("drawer-open");
    };
  }, [open]);

  const close = () => {
    setOpen(false);
    menu.current?.focus();
  };

  const sections: NavSection[] = [
    { title: "Overview", items: [{ href: "/", label: "Home" }] },
    {
      title: "Owner",
      items: [
        { href: "/status", label: "Status" },
        { href: "/questions", label: "Questions", count: openCount },
        { href: "/conversations", label: "Conversations" },
      ],
    },
    {
      title: "Operations",
      items: [
        { href: "/decisions", label: "Controller log" },
        { href: "/turns", label: "Agent activity" },
        { href: "/runbook", label: "Runbook" },
        { href: "/screen-rules", label: "Screen rules" },
        { href: "/schedules", label: "Schedules" },
        { href: "/telemetry", label: "Telemetry" },
      ],
    },
  ];

  return (
    <div className="shell">
      <a className="skip" href="#main">Skip to content</a>
      <aside id="sidebar" ref={sidebar} className="sidebar" data-open={open ? "true" : "false"} aria-label="Sections">
        <Link className="brand" href="/">
          hgl-ai <span>console</span>
        </Link>
        <nav aria-label="Main" className="nav">
          {sections.map((section) => (
            <section key={section.title} className="nav-section">
              <h2 className="nav-title">{section.title}</h2>
              <ul>
                {section.items.map((item) => (
                  <li key={item.href}>
                    <Link
                      className="nav-link"
                      href={item.href}
                      aria-current={isActive(item.href, path) ? "page" : undefined}
                    >
                      <span>{item.label}</span>
                      {item.count !== null && item.count !== undefined
                        ? <span className="nav-count" aria-label={`${item.count} open`}>{item.count}</span>
                        : null}
                    </Link>
                  </li>
                ))}
              </ul>
            </section>
          ))}
        </nav>
        {user ? (
          <div className="account">
            <p className="account-user" title={user}>{user}</p>
            {csrf ? (
              <form method="post" action="/auth/signout">
                <input type="hidden" name="csrf" value={csrf} />
                <button className="btn-quiet" type="submit">Sign out</button>
              </form>
            ) : null}
          </div>
        ) : null}
      </aside>

      {open ? <div className="drawer-backdrop" onClick={close} aria-hidden="true" /> : null}

      <div className="shell-main">
        <header className="topbar">
          <button
            ref={menu}
            type="button"
            className="icon-btn menu-btn"
            aria-label={open ? "Close menu" : "Open menu"}
            aria-expanded={open}
            aria-controls="sidebar"
            onClick={() => (open ? close() : setOpen(true))}
          >
            <span aria-hidden="true">☰</span>
          </button>
          <nav className="breadcrumb" aria-label="Breadcrumb">
            <ol>
              <li>{info.section}</li>
              <li aria-current="page">{info.title}</li>
            </ol>
          </nav>
          <ThemeSelect />
        </header>
        <main id="main" className="page" tabIndex={-1}>
          {children}
        </main>
      </div>
    </div>
  );
}
