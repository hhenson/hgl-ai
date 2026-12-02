import { useEffect, useState, type FormEvent, type ReactNode } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  getConversations, getDecisions, getQuestions, getThread, postOwner, SessionExpired, type ThreadDetail,
} from "./api";
import { useOwnerDraft } from "./OwnerDrafts";
import { Link, navigate } from "./navigation";
import { realStamp } from "./parse";
import { Stamp } from "./OwnerTime";
import { OwnerMarkdown, StatusReports } from "./StatusReports";
import { ThreadList, threadPath } from "./ThreadList";
import { KindBadge, PageHeader, PriorityBadge, StateBadge } from "./ui";

const refresh = 15_000;

export function Status() {
  const decisions = useQuery({ queryKey: ["decisions"], queryFn: getDecisions, refetchInterval: 60_000 });
  const [expanded, setExpanded] = useState(
    () => typeof window !== "undefined" && window.location.hash === "#decisions",
  );
  useEffect(() => {
    if (decisions.data && typeof window !== "undefined" && window.location.hash === "#decisions") {
      setExpanded(true);
      document.getElementById("decisions")?.scrollIntoView();
    }
  }, [decisions.data]);
  const lines = (decisions.data ?? []).slice().reverse();
  return (
    <>
      <PageHeader title="Status" subtitle="Reports from the controller and coordinator, newest first." />
      <section className="card" aria-label="Status reports">
        <StatusReports />
      </section>
      {decisions.isError && <p role="alert">Could not read the recent decisions.</p>}
      {!!decisions.data?.length && (
        <section className="card decisions-card" id="decisions">
          <details open={expanded} onToggle={(event) => setExpanded(event.currentTarget.open)}>
            <summary>
              <span className="summary-title">Recent decisions</span>
              <span className="meta">newest {decisions.data.length}</span>
            </summary>
            <ul className="decision-lines">
              {lines.map((line, index) => {
                const space = line.indexOf(" ");
                const at = line.slice(0, space);
                return (
                  <li key={index}>
                    {space > 0 && realStamp(at) ? <><Stamp at={at} /> {line.slice(space + 1)}</> : line}
                  </li>
                );
              })}
            </ul>
          </details>
        </section>
      )}
    </>
  );
}

export function Questions() {
  const { data, isError } = useQuery({ queryKey: ["questions"], queryFn: getQuestions, refetchInterval: refresh });
  if (isError) return (
    <>
      <PageHeader title="Questions" subtitle="Questions from the fleet, open first by priority." />
      <p role="alert">Could not read the questions.</p>
    </>
  );
  return (
    <>
      <PageHeader title="Questions" subtitle="Questions from the fleet, open first by priority." />
      <section className="card" aria-labelledby="questions-open">
        <div className="card-heading">
          <h2 id="questions-open">Open</h2>
          {data ? <span className="count">{data.open.length}</span> : null}
        </div>
        {!data ? <p className="empty">Loading questions…</p> : <ThreadList rows={data.open} empty="No open question." />}
      </section>
      <section className="card" aria-labelledby="questions-done">
        <div className="card-heading">
          <h2 id="questions-done">Answered or withdrawn</h2>
        </div>
        {!data ? <p className="empty">Loading questions…</p> : <ThreadList rows={data.done} empty="No answered or withdrawn question." />}
      </section>
    </>
  );
}

function fields(event: FormEvent<HTMLFormElement>): Record<string, string> {
  event.preventDefault();
  return Object.fromEntries(Array.from(new FormData(event.currentTarget), ([name, value]) => [name, String(value)]));
}

function OwnerForm({ path, csrf, children, submit, onSent, start = false }: {
  path: string; csrf: string; children?: ReactNode; submit: string; onSent?: () => void; start?: boolean;
}) {
  const client = useQueryClient();
  const mutation = useMutation({
    mutationFn: (data: Record<string, string>) => postOwner(path, csrf, data),
    retry: false,
    onSuccess: async (result) => {
      onSent?.();
      await Promise.all(["thread", "conversations", "questions", "session", "decisions"].map(key =>
        client.invalidateQueries({ queryKey: [key] })));
      if (start && result.filed) navigate(threadPath(result.id));
    },
  });
  return <form className="owner-form" onSubmit={event => {
    const data = fields(event);
    if (!mutation.isPending) mutation.mutate(data);
  }}>
    <fieldset disabled={mutation.isPending}>{children}
      <button type="submit" className="btn">{submit}</button>
    </fieldset>
    {mutation.isError && <p role="alert">{mutation.error.message}</p>}
    {mutation.isSuccess && !mutation.data.filed && <p role="status">Sent. The <Link href={threadPath(mutation.data.id)}>thread</Link> will update after the console processes the event.</p>}
  </form>;
}

export function ConversationList({ filters }: { filters: string }) {
  const { data, isError } = useQuery({ queryKey: ["conversations", filters], queryFn: () => getConversations(filters), refetchInterval: refresh });
  if (isError) return <p role="alert">Could not read the conversations.</p>;
  if (!data) return <p className="empty">Loading threads…</p>;
  return <>
    <p className="meta">{data.count} found{data.count > data.threads.length && `, showing ${data.threads.length}`}</p>
    <ThreadList rows={data.threads} empty="No conversation found." />
  </>;
}

export function Conversations({ search, csrf }: { search: string; csrf: string }) {
  const draft = useOwnerDraft("/api/conversations");
  const params = new URLSearchParams(search);
  if (!params.has("kind")) params.set("kind", "conversation");
  return <>
    <PageHeader title="Conversations" subtitle="Talk with the controller and the architect. Find a thread or start one." />
    <section className="card" aria-labelledby="conversations-find">
      <h2 id="conversations-find">Find threads</h2>
      <form key={search} className="owner-form filters" onSubmit={event => navigate(`/conversations?${new URLSearchParams(fields(event))}`)}>
        <label>Description<input name="q" defaultValue={params.get("q") ?? ""} /></label>
        <label>Issue<input name="issue" defaultValue={params.get("issue") ?? ""} /></label>
        <label>Kind<select name="kind" defaultValue={params.get("kind") ?? ""}>
          <option value="">All threads</option><option value="conversation">Conversations</option><option value="question">Questions</option>
        </select></label>
        <label>State<select name="state" defaultValue={params.get("state") ?? ""}>
          <option value="">Any state</option>{["open", "closed", "answered", "withdrawn"].map(s => <option key={s}>{s}</option>)}
        </select></label>
        <label>From<input name="since" type="date" defaultValue={params.get("since") ?? ""} /></label>
        <label>To<input name="until" type="date" defaultValue={params.get("until") ?? ""} /></label>
        <button className="btn" type="submit">Search</button>
      </form>
    </section>
    <section className="card" aria-labelledby="conversations-list">
      <h2 id="conversations-list">Threads</h2>
      <ConversationList filters={params.toString()} />
    </section>
    <section className="card" aria-labelledby="conversations-start">
      <h2 id="conversations-start">Start a conversation</h2>
      <OwnerForm path="/api/conversations" csrf={csrf} submit="Start" start onSent={draft.clearSubmitted}>
        <label>Short description<input {...draft.field("title")} required maxLength={200} /></label>
        <label>Issue (optional)<input {...draft.field("issue")} maxLength={100} placeholder="repo#number" /></label>
        <label>Message<textarea {...draft.field("body")} required rows={4} /></label>
      </OwnerForm>
    </section>
  </>;
}

function AnswerForm({ detail, csrf, path }: { detail: ThreadDetail; csrf: string; path: string }) {
  const { suggested, options } = detail;
  const draft = useOwnerDraft(path);
  const choice = draft.field("choice", suggested ? "accept" : options.length ? "option" : "other");
  return <OwnerForm csrf={csrf} path={path} submit="Send the answer" onSent={draft.clearSubmitted}>
    <label>Your answer<select {...choice}>
      {suggested && <option value="accept">Accept the suggestion</option>}
      {!!options.length && <option value="option">Pick an option</option>}
      <option value="reject">Reject</option><option value="other">Answer in my own words</option>
    </select></label>
    {choice.value === "option" && <label>Option<select {...draft.field("option", options[0]?.label)}>{options.map(o => <option key={o.label} value={o.label}>{o.label}: {o.line}</option>)}</select></label>}
    {choice.value === "other" && <label>Your words<textarea {...draft.field("text")} required rows={4} /></label>}
    <label>Note (optional)<textarea {...draft.field("note")} rows={2} /></label>
  </OwnerForm>;
}

export function ThreadPage({ id, csrf }: { id: string; csrf: string }) {
  const query = useQuery({ queryKey: ["thread", id], queryFn: () => getThread(id), refetchInterval: refresh });
  const path = `/api/threads/${encodeURIComponent(id)}`;
  const reply = useOwnerDraft(path + "/message");
  if (query.isError && (!query.data || query.error instanceof SessionExpired)) {
    return (
      <>
        <PageHeader title="Thread" subtitle="This thread could not be read." />
        <p role="alert">{query.error.message}</p>
      </>
    );
  }
  const d = query.data;
  if (!d) return <><PageHeader title="Thread" subtitle="Loading…" /><p role="status">Loading thread…</p></>;
  const t = d.thread;
  const canAnswer = t.kind === "question" && t.state === "open";
  const canReply = t.state === "open" || t.kind === "question";
  const canClose = t.kind === "conversation" && t.state === "open";
  const hasActions = canAnswer || canReply || canClose;
  return <>
    <PageHeader
      title={t.title}
      subtitle={
        <>
          <PriorityBadge priority={t.priority} /> <StateBadge state={t.state} /> <KindBadge kind={t.kind} />
          {t.issue ? <> <span>{t.issue}</span></> : null}
          <> <span>{t.seat}</span></>
          <> <Stamp at={t.created_at} /></>
        </>
      }
      actions={d.slack ? <a className="btn-quiet" href={d.slack}>Open in Slack</a> : undefined}
    />
    {query.isError && <p role="status" className="banner">Reconnecting to the thread…</p>}
    <div className="thread-layout">
      <div className="thread-main">
        {d.context && <section className="card" aria-labelledby="thread-context"><h2 id="thread-context">Context</h2><div className="report"><OwnerMarkdown>{d.context}</OwnerMarkdown></div></section>}
        {d.question && <section className="card" aria-labelledby="thread-question"><h2 id="thread-question">Question</h2><div className="report"><OwnerMarkdown>{d.question}</OwnerMarkdown></div></section>}
        {!!d.options.length && (
          <section className="card" aria-labelledby="thread-options">
            <h2 id="thread-options">Options</h2>
            <ul>{d.options.map(o => <li key={o.label}><strong>{o.label}</strong> {o.line} {o.label === d.suggested && "(suggested)"}</li>)}</ul>
          </section>
        )}
        {d.answer && (
          <section className="card" aria-labelledby="thread-answer">
            <h2 id="thread-answer">Answer</h2>
            <p>{d.answer.body} [{d.answer.author}, <Stamp at={d.answer.at} />]</p>
          </section>
        )}
        {!!d.messages.length && (
          <section className="card" aria-labelledby="thread-messages">
            <h2 id="thread-messages">Messages</h2>
            <ol className="messages">{d.messages.map((m, i) => <li key={i} className="report">
              <p className="meta">{m.author}, <Stamp at={m.at} /> {m.owner && "(owner)"} · {m.source}</p>
              {m.signed_answer && d.answer
                ? <p>{m.body} [{d.answer.author}, <Stamp at={d.answer.at} />]</p>
                : <OwnerMarkdown>{m.body}</OwnerMarkdown>}
            </li>)}</ol>
          </section>
        )}
      </div>
      {hasActions && (
        <aside className="thread-actions" aria-label="Actions">
          {canAnswer && <section className="card"><h2>Answer</h2><AnswerForm detail={d} csrf={csrf} path={path + "/answer"} /></section>}
          {canReply && (
            <section className="card">
              <h2>Reply</h2>
              <OwnerForm path={path + "/message"} csrf={csrf} submit="Send" onSent={reply.clearSubmitted}>
                <label>Message to {t.seat}<textarea {...reply.field("body")} required rows={4} /></label>
              </OwnerForm>
            </section>
          )}
          {canClose && <section className="card"><h2>Close</h2><OwnerForm path={path + "/close"} csrf={csrf} submit="Close the conversation" /></section>}
        </aside>
      )}
    </div>
  </>;
}
