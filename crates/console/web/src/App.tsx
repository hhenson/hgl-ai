import { lazy, Suspense, useEffect } from "react";
import { useQuery } from "@tanstack/react-query";
import { getSession, SessionExpired } from "./api";
import { Conversations, Questions, Status, ThreadPage } from "./OwnerPages";
import { OwnerDrafts } from "./OwnerDrafts";
import { OwnerTimeZone } from "./OwnerTime";
import { Link, usePage } from "./navigation";
import type { Store } from "./store";

const Telemetry = lazy(() => import("./Telemetry"));
const pages: Record<string, string> = { "/": "Status", "/questions": "Questions", "/conversations": "Conversations", "/telemetry": "Telemetry" };

export function App({ store }: { store: Store }) {
  const page = usePage();
  const [path, search = ""] = page.split("?");
  const title = pages[path] ?? "Thread";
  useEffect(() => {
    document.title = title + " · hgl-ai console";
    if (!window.location.hash) window.scrollTo(0, 0);
  }, [page, title]);

  const session = useQuery({ queryKey: ["session"], queryFn: getSession, refetchInterval: 30_000, refetchIntervalInBackground: true, retry: false });
  const expired = session.error instanceof SessionExpired;
  const signedIn = expired ? undefined : session.data;
  const open = signedIn?.open_questions;
  const openCount = open ? Object.values(open).reduce((a, b) => a + b, 0) : null;
  let content;
  if (expired) {
    content = <p role="status">Returning to sign-in…</p>;
  } else if (path === "/telemetry") {
    content = <Suspense fallback={<p role="status">Loading telemetry…</p>}>
      <Telemetry store={store} session={session.data} sessionValid={session.isSuccess} />
    </Suspense>;
  } else if (!signedIn) {
    content = <p role="status">{session.isError ? "Could not read your session." : "Loading console…"}</p>;
  } else {
    switch (path) {
      case "/": content = <Status />; break;
      case "/questions": content = <Questions />; break;
      case "/conversations": content = <Conversations search={search} csrf={signedIn.csrf} />; break;
      default: content = <ThreadPage key={path} id={path.slice(3)} csrf={signedIn.csrf} />;
    }
  }
  return (
    <>
      <a className="skip" href="#main">Skip to content</a>
      <header className="flex flex-wrap items-center gap-x-4 gap-y-2 border-b border-line bg-panel px-4 py-3">
        <p className="m-0 font-semibold">hgl-ai console</p>
        <nav aria-label="Main">
          <ul className="m-0 flex list-none flex-wrap gap-x-4 gap-y-1 p-0">
            {[
              ["/", "Status"], ["/questions", "Questions" + (openCount === null ? "" : ` (${openCount} open)`)],
              ["/conversations", "Conversations"], ["/telemetry", "Telemetry"],
            ].map(([href, label]) => <li key={href}><Link href={href} aria-current={href === path ? "page" : undefined}>{label}</Link></li>)}
          </ul>
        </nav>
        <form className="ml-auto flex items-center gap-2 max-sm:ml-0" method="post" action="/auth/signout">
          <input type="hidden" name="csrf" value={signedIn?.csrf ?? ""} />
          <span className="text-sm text-muted">{signedIn?.user ?? ""}</span>
          <button type="submit" className="btn">Sign out</button>
        </form>
      </header>
      <main id="main" className="mx-auto max-w-[100rem] p-4 max-sm:px-2">
        {signedIn?.notification_warning && <p role="alert">{signedIn.notification_warning}</p>}
        {signedIn && session.isError && <p role="status">Reconnecting to the console…</p>}
        {title !== "Thread" && <h1 className="mb-3 mt-1 text-2xl font-semibold">{title}</h1>}
        <div className={path === "/telemetry" ? undefined : "owner-page"}>
          <OwnerTimeZone.Provider value={signedIn?.timezone ?? "UTC"}>
            <OwnerDrafts key={signedIn?.csrf}>{content}</OwnerDrafts>
          </OwnerTimeZone.Provider>
        </div>
      </main>
    </>
  );
}
