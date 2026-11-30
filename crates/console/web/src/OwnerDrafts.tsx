import { createContext, useContext, useState, type ChangeEvent, type ReactNode } from "react";

type Draft = Record<string, string>;
type Drafts = Record<string, Draft>;
const empty: Draft = {};
const DraftContext = createContext<{
  drafts: Drafts;
  setDrafts: React.Dispatch<React.SetStateAction<Drafts>>;
} | null>(null);

// Mounted once per signed-in session, above routing and thread refreshes.
export function OwnerDrafts({ children }: { children: ReactNode }) {
  const [drafts, setDrafts] = useState<Drafts>({});
  return <DraftContext.Provider value={{ drafts, setDrafts }}>{children}</DraftContext.Provider>;
}

export function useOwnerDraft(path: string) {
  const context = useContext(DraftContext);
  if (!context) throw new Error("Owner drafts need a signed-in session.");
  const { drafts, setDrafts } = context;
  const draft = drafts[path] ?? empty;
  function field(name: string, fallback = "") {
    return {
      name, value: draft[name] ?? fallback,
      onChange: (event: ChangeEvent<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement>) => {
        const value = event.currentTarget.value;
        setDrafts(current => ({ ...current, [path]: { ...current[path], [name]: value } }));
      },
    };
  }
  // A reply may finish after the owner navigates away and starts another draft.
  function clearSubmitted() {
    setDrafts(current => {
      if (current[path] !== draft) return current;
      const next = { ...current };
      delete next[path];
      return next;
    });
  }
  return { field, clearSubmitted };
}
