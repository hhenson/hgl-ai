import { useEffect, useState, type FormEvent, type ReactNode } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  getConversations, getDecisions, getQuestions, getThread, postOwner, SessionExpired, type ThreadDetail, type ThreadSummary,
} from "./api";
import { useOwnerDraft } from "./OwnerDrafts";
import { Link, navigate } from "./navigation";
import { realStamp } from "./parse";
import { Stamp } from "./OwnerTime";
import { OwnerMarkdown, StatusReports } from "./StatusReports";

const refresh = 15_000;
const threadPath = (id: string) => `/t/${encodeURIComponent(id)}`;

export function Status() {
  const decisions = useQuery({ queryKey: ["decisions"], queryFn: getDecisions, refetchInterval: 60_000 });
  const [expanded, setExpanded] = useState(window.location.hash === "#decisions");
  useEffect(() => {
    if (decisions.data && window.location.hash === "#decisions") {
      setExpanded(true);
      document.getElementById("decisions")?.scrollIntoView();
    }
  }, [decisions.data]);
  return <><StatusReports />
    {decisions.isError && <p role="alert">Could not read the recent decisions.</p>}
    {!!decisions.data?.length && <details id="decisions" open={expanded} onToggle={e => setExpanded(e.currentTarget.open)}>
      <summary>Recent decisions</summary>
      <div className="whitespace-pre-wrap">{decisions.data.map((line, i) => {
        const space = line.indexOf(" ");
        const at = line.slice(0, space);
        return <div key={i}>{space > 0 && realStamp(at) ? <><Stamp at={at} />{line.slice(space)}</> : line}</div>;
      })}</div>
    </details>}
  </>;
}

function ThreadList({ rows }: { rows: ThreadSummary[] }) {
  return <ul className="thread-list">{rows.map(t =>
    <li key={t.id}><Link href={threadPath(t.id)}>{t.title}</Link>
      <p className="meta">{[t.priority, t.state, t.issue, t.seat].filter(Boolean).join(" · ")} · <Stamp at={t.created_at} /></p>
    </li>
  )}</ul>;
}

export function Questions() {
  const { data, isError } = useQuery({ queryKey: ["questions"], queryFn: getQuestions, refetchInterval: refresh });
  if (isError) return <p role="alert">Could not read the questions.</p>;
  if (!data) return <p role="status">Loading questions…</p>;
  return <><h2>Open</h2>{data.open.length ? <ThreadList rows={data.open} /> : <p>No open question.</p>}
    <h2>Answered or withdrawn</h2><ThreadList rows={data.done} /></>;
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
  if (!data) return <p role="status">Loading threads…</p>;
  return <><p className="meta">{data.count} found{data.count > data.threads.length && `, showing ${data.threads.length}`}</p>
    <ThreadList rows={data.threads} /></>;
}

export function Conversations({ search, csrf }: { search: string; csrf: string }) {
  const draft = useOwnerDraft("/api/conversations");
  const params = new URLSearchParams(search);
  if (!params.has("kind")) params.set("kind", "conversation");
  return <>
    <h2>Find threads</h2>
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
    <ConversationList filters={params.toString()} />
    <h2>Start a conversation</h2>
    <OwnerForm path="/api/conversations" csrf={csrf} submit="Start" start onSent={draft.clearSubmitted}>
      <label>Short description<input {...draft.field("title")} required maxLength={200} /></label>
      <label>Issue (optional)<input {...draft.field("issue")} maxLength={100} placeholder="repo#number" /></label>
      <label>Message<textarea {...draft.field("body")} required rows={4} /></label>
    </OwnerForm>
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
  if (query.isError && (!query.data || query.error instanceof SessionExpired)) return <p role="alert">{query.error.message}</p>;
  const d = query.data;
  if (!d) return <p role="status">Loading thread…</p>;
  const t = d.thread;
  return <>
    {query.isError && <p role="status">Reconnecting to the thread…</p>}
    <h1>{t.title}</h1>
    <p className="meta">{[t.kind, t.priority, t.state, t.issue, t.seat].filter(Boolean).join(" · ")} · <Stamp at={t.created_at} /></p>
    {d.slack && <p><a href={d.slack}>Open in Slack</a></p>}
    {d.context && <><h2>Context</h2><div className="report"><OwnerMarkdown>{d.context}</OwnerMarkdown></div></>}
    {d.question && <><h2>Question</h2><div className="report"><OwnerMarkdown>{d.question}</OwnerMarkdown></div></>}
    {!!d.options.length && <><h2>Options</h2><ul>{d.options.map(o => <li key={o.label}><strong>{o.label}</strong> {o.line} {o.label === d.suggested && "(suggested)"}</li>)}</ul></>}
    {d.answer && <><h2>Answer</h2><p>{d.answer.body} [{d.answer.author}, <Stamp at={d.answer.at} />]</p></>}
    {!!d.messages.length && <><h2>Messages</h2><ol>{d.messages.map((m, i) => <li key={i} className="report">
      <p className="meta">{m.author}, <Stamp at={m.at} /> {m.owner && "(owner)"} · {m.source}</p>
      {m.signed_answer && d.answer
        ? <p>{m.body} [{d.answer.author}, <Stamp at={d.answer.at} />]</p>
        : <OwnerMarkdown>{m.body}</OwnerMarkdown>}
    </li>)}</ol></>}
    {t.kind === "question" && t.state === "open" && <><h2>Answer</h2><AnswerForm detail={d} csrf={csrf} path={path + "/answer"} /></>}
    {(t.state === "open" || t.kind === "question") && <><h2>Reply</h2>
      <OwnerForm path={path + "/message"} csrf={csrf} submit="Send" onSent={reply.clearSubmitted}><label>Message to {t.seat}<textarea {...reply.field("body")} required rows={4} /></label></OwnerForm></>}
    {t.kind === "conversation" && t.state === "open" && <OwnerForm path={path + "/close"} csrf={csrf} submit="Close the conversation" />}
  </>;
}
