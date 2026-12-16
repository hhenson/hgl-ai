// The telemetry page: the console's header, the tabs grouped into Fleet, Delivery and
// Insight (the selected tab is the URL fragment), and the grids, kept current from the
// hub. Conversations and Status reports moved to the Owner pages; their old fragments
// redirect there (hgl-ai#728 phase 5).

import * as Tabs from "@radix-ui/react-tabs";
import { useQuery } from "@tanstack/react-query";
import { Fragment, useContext, useEffect, useState, useSyncExternalStore } from "react";
import { getBuildersTelemetry, getViewer, type Session } from "./api";
import { BuildersTable } from "./Builders";
import { BacklogBars, UsageMeters } from "./Charts";
import { Grid } from "./Grid";
import { start } from "./hub";
import type { Connection, Store } from "./store";
import { OwnerTimeZone, Stamp } from "./OwnerTime";
import { relative } from "./parse";
import { GROUPS, TABS, type TabNote } from "./tables";
import { PageHeader } from "./ui";

const LABEL: Record<Connection, string> = {
  connecting: "Connecting to the hub…",
  connected: "Live",
  reconnecting: "Reconnecting…",
  disconnected: "Disconnected",
  failed: "Cannot reach the hub; retrying",
};

/** Where a tab's old fragment goes now that its view moved to the Owner pages. */
const MOVED: Record<string, string> = {
  conversations: "/conversations",
  reports: "/status",
};

/** What a hash resolves to: a tab id, or the page a moved view now lives on. */
export function resolveHash(hash: string): { tab: string } | { path: string } {
  const moved = MOVED[hash];
  if (moved) return { path: moved };
  return { tab: TABS.some((t) => t.id === hash) ? hash : TABS[0].id };
}

function Reading({ note }: { note: TabNote }) {
  const { prefix, readAt, suffix } = note;
  return (
    <p className="meta mt-3">
      {prefix}
      {readAt === null ? "Read never." : <>Read {relative(readAt, Date.now())} (<Stamp at={readAt} />).</>}
      {suffix}
    </p>
  );
}

export default function Telemetry({ store, session, sessionValid }: { store: Store; session?: Session; sessionValid: boolean }) {
  const timezone = useContext(OwnerTimeZone);
  const viewer = useQuery({ queryKey: ["viewer"], queryFn: getViewer, enabled: sessionValid, staleTime: Infinity, gcTime: Infinity });
  const builders = useQuery({
    queryKey: ["telemetry-builders"],
    queryFn: async () => {
      const requestOrder = store.beginBuildersRequest();
      return { ...await getBuildersTelemetry(), requestOrder };
    },
    enabled: sessionValid,
    refetchInterval: 5_000,
    refetchIntervalInBackground: true,
  });
  const meta = useSyncExternalStore(store.onMeta, store.getMeta, store.getMeta);
  const [tab, setTab] = useState(() => {
    const r = resolveHash(window.location.hash.slice(1));
    return "tab" in r ? r.tab : TABS[0].id;
  });

  useEffect(() => {
    const on = () => {
      const r = resolveHash(window.location.hash.slice(1));
      if ("path" in r) {
        // A moved view: follow it and leave no fragment behind.
        history.replaceState(null, "", r.path);
        window.dispatchEvent(new PopStateEvent("popstate"));
        return;
      }
      setTab(r.tab);
    };
    on();
    window.addEventListener("hashchange", on);
    return () => window.removeEventListener("hashchange", on);
  }, []);
  useEffect(() => {
    const d = session;
    store.setContext({
      openQuestions: d?.open_questions ?? null,
      ...(d ? { staleAfterMs: d.stale_after_secs * 1000, hostsTtlMs: d.hosts_ttl_secs * 1000, forgeLinks: d.forge_links, githubRepos: d.github_repos ?? [], workLabels: d.work_labels } : {}),
    });
  }, [store, session]);
  // Remounts see the original request order, even across a watch reconnect.
  useEffect(() => {
    store.setContext({ buildersSnapshot: builders.isError ? null : builders.data ?? null }, builders.data?.requestOrder);
  }, [store, builders.data, builders.isError]);
  useEffect(() => {
    if (!sessionValid || !viewer.data) return;
    const close = start(viewer.data, store);
    return () => void close();
  }, [store, viewer.data, sessionValid]);
  // On a narrow screen the tab strip scrolls sideways: keep the selected tab in view.
  useEffect(() => {
    document.getElementById(`tab-${tab}`)?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [tab]);
  // Ages move with the clock.
  useEffect(() => {
    const t = setInterval(() => store.flush(), 30_000);
    return () => clearInterval(t);
  }, [store]);

  const select = (id: string) => {
    history.replaceState(null, "", `#${id}`);
    setTab(id);
  };
  const status =
    viewer.error ? `No hub credential: ${(viewer.error as Error).message}` :
    meta.connection === "connected" && meta.updated !== null ? <>Live; updated <Stamp at={meta.updated} /></> :
    LABEL[meta.connection] + (meta.detail ? `: ${meta.detail}` : "");
  const live = meta.connection === "connected";

  return (
    <>
      <PageHeader title="Telemetry" subtitle="Live fleet data from the hub." />
      <p className="meta flex items-center gap-2" role="status" aria-live="polite">
        <span className={`inline-block size-2.5 rounded-full ${live ? "bg-ok" : meta.connection === "failed" || meta.connection === "disconnected" || viewer.error ? "bg-warn" : "bg-pending"}`} aria-hidden="true" />
        {status}
      </p>
      <Tabs.Root value={tab} onValueChange={select} activationMode="manual">
        <Tabs.List aria-label="Telemetry" className="tabs mt-2 flex items-center gap-1 overflow-x-auto border-b border-line bg-bg">
          {GROUPS.map((group) => (
            <Fragment key={group}>
              <span className="tab-group" role="presentation">{group}</span>
              {TABS.filter((t) => t.group === group).map((t) => (
                <Tabs.Trigger key={t.id} value={t.id} id={`tab-${t.id}`} className="tab">
                  {t.label}
                  {t.count && meta.counts[t.id] !== undefined ? <span className="count">{meta.counts[t.id]}</span> : null}
                </Tabs.Trigger>
              ))}
            </Fragment>
          ))}
        </Tabs.List>
        {TABS.map((t) => (
          // Every panel stays mounted, so a grid keeps its sort, filter and scroll.
          <Tabs.Content key={t.id} value={t.id} forceMount className="panel">
            {meta.notes[t.id] ? <Reading note={meta.notes[t.id]} /> : null}
            {t.chart === "usage" ? <UsageMeters store={store} /> : t.chart === "backlog" ? <BacklogBars store={store} /> : null}
            {t.id === "hosts" ? <BuildersTable store={store} timezone={timezone} /> : null}
            {t.tables.map((d) => (
              d.id === "builders" ? (
                <BuildersTable key={d.id} store={store} timezone={timezone} />
              ) : (
                <section key={d.id} aria-label={d.caption}>
                  <p className="caption">{d.caption}</p>
                  <Grid def={d} store={store} timezone={timezone} />
                </section>
              )
            ))}
          </Tabs.Content>
        ))}
      </Tabs.Root>
    </>
  );
}
