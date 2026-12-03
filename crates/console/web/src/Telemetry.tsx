// The telemetry page: the console's header, a tab per status area (the selected tab is
// the URL fragment), and the grids, kept current from the hub.

import * as Tabs from "@radix-ui/react-tabs";
import { useQuery } from "@tanstack/react-query";
import { useContext, useEffect, useState, useSyncExternalStore } from "react";
import { getViewer, type Session } from "./api";
import { BacklogBars, UsageMeters } from "./Charts";
import { StatusReports } from "./StatusReports";
import { Grid } from "./Grid";
import { start } from "./hub";
import type { Connection, Store } from "./store";
import { ConversationList } from "./OwnerPages";
import { OwnerTimeZone, Stamp } from "./OwnerTime";
import { relative } from "./parse";
import { TABS, type TabNote } from "./tables";
import { PageHeader } from "./ui";

const LABEL: Record<Connection, string> = {
  connecting: "Connecting to the hub…",
  connected: "Live",
  reconnecting: "Reconnecting…",
  disconnected: "Disconnected",
  failed: "Cannot reach the hub; retrying",
};

function tabFromHash(): string {
  const h = window.location.hash.slice(1);
  return TABS.some((t) => t.id === h) ? h : TABS[0].id;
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
  const meta = useSyncExternalStore(store.onMeta, store.getMeta);
  const [tab, setTab] = useState(tabFromHash);

  useEffect(() => {
    const on = () => setTab(tabFromHash());
    window.addEventListener("hashchange", on);
    return () => window.removeEventListener("hashchange", on);
  }, []);
  useEffect(() => {
    const d = session;
    store.setContext({
      openQuestions: d?.open_questions ?? null,
      ...(d ? { staleAfterMs: d.stale_after_secs * 1000, hostsTtlMs: d.hosts_ttl_secs * 1000, githubOwner: d.github_owner, githubWebUrl: d.github_web_url, githubRepos: d.github_repos ?? [], workLabels: d.work_labels } : {}),
    });
  }, [store, session]);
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
        <Tabs.List aria-label="Telemetry" className="tabs mt-2 flex gap-1 overflow-x-auto border-b border-line bg-bg">
          {TABS.map((t) => (
            <Tabs.Trigger key={t.id} value={t.id} id={`tab-${t.id}`} className="tab">
              {t.label}
              {t.count && meta.counts[t.id] !== undefined ? <span className="count">{meta.counts[t.id]}</span> : null}
            </Tabs.Trigger>
          ))}
        </Tabs.List>
        {TABS.map((t) => (
          // Every panel stays mounted, so a grid keeps its sort, filter and scroll.
          <Tabs.Content key={t.id} value={t.id} forceMount className="panel">
            {meta.notes[t.id] ? <Reading note={meta.notes[t.id]} /> : null}
            {t.id === "reports" && tab === t.id && sessionValid ? <StatusReports /> : null}
            {t.id === "conversations" && tab === t.id && sessionValid ? <ConversationList filters="kind=conversation" /> : null}
            {t.chart === "usage" ? <UsageMeters store={store} /> : t.chart === "backlog" ? <BacklogBars store={store} /> : null}
            {t.tables.map((d) => (
              <section key={d.id} aria-label={d.caption}>
                <p className="caption">{d.caption}</p>
                <Grid def={d} store={store} timezone={timezone} />
              </section>
            ))}
          </Tabs.Content>
        ))}
      </Tabs.Root>
    </>
  );
}
