import { lazy, Suspense, useEffect } from "react";
import { useQuery } from "@tanstack/react-query";
import { getSession, SessionExpired } from "./api";
import { Decisions } from "./Decisions";
import { Conversations, Questions, Status, ThreadPage } from "./OwnerPages";
import { Overview } from "./Overview";
import { Runbook } from "./Runbook";
import { ScreenRules } from "./ScreenRules";
import { Schedules } from "./Schedules";
import { TurnDetail, Turns } from "./Turns";
import { OwnerDrafts } from "./OwnerDrafts";
import { OwnerTimeZone } from "./OwnerTime";
import { ForgeLinksContext } from "./StatusReports";
import { Link, usePage } from "./navigation";
import { routeInfo, Shell } from "./Shell";
import type { Store } from "./store";

const Telemetry = lazy(() => import("./Telemetry"));

export function App({ store }: { store: Store }) {
  const page = usePage();
  const [path, search = ""] = page.split("?");
  const { title } = routeInfo(path);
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
    content = (
      <Suspense fallback={<p role="status">Loading telemetry…</p>}>
        <Telemetry store={store} session={session.data} sessionValid={session.isSuccess} />
      </Suspense>
    );
  } else if (!signedIn) {
    content = <p role="status">{session.isError ? "Could not read your session." : "Loading console…"}</p>;
  } else {
    switch (path) {
      case "/":
        content = <Overview />;
        break;
      case "/status":
        content = <Status />;
        break;
      case "/questions":
        content = <Questions />;
        break;
      case "/conversations":
        content = <Conversations search={search} csrf={signedIn.csrf} />;
        break;
      case "/decisions":
        content = <Decisions search={search} session={signedIn} />;
        break;
      case "/runbook":
        content = <Runbook />;
        break;
      case "/screen-rules":
        content = <ScreenRules />;
        break;
      case "/schedules":
        content = <Schedules csrf={signedIn.csrf} />;
        break;
      case "/turns":
        content = <Turns search={search} session={signedIn} />;
        break;
      default:
        content = path.startsWith("/turns/")
          ? <TurnDetail key={path} id={decodeURIComponent(path.slice("/turns/".length))} session={signedIn} />
          : path.startsWith("/t/")
            ? <ThreadPage key={path} id={path.slice(3)} csrf={signedIn.csrf} />
            : <><p>This page does not exist.</p><p><Link href="/">Go to the overview</Link>.</p></>;
    }
  }

  return (
    <Shell path={path} user={signedIn?.user} csrf={signedIn?.csrf} openCount={openCount}>
      {signedIn?.notification_warning && <p role="alert" className="banner">{signedIn.notification_warning}</p>}
      {signedIn && session.isError && <p role="status" className="banner">Reconnecting to the console…</p>}
      <OwnerTimeZone.Provider value={signedIn?.timezone ?? "UTC"}>
        <ForgeLinksContext.Provider value={signedIn?.forge_links}>
          <OwnerDrafts key={signedIn?.csrf}>{content}</OwnerDrafts>
        </ForgeLinksContext.Provider>
      </OwnerTimeZone.Provider>
    </Shell>
  );
}
