import { createContext, useContext } from "react";
import { ownerTime, realStamp, stampMs } from "./parse";

export const OwnerTimeZone = createContext("UTC");

/** A local label with the exact UTC instant on hover. Keep unparseable legacy text. */
export function Stamp({ at }: { at: number | string }) {
  const timezone = useContext(OwnerTimeZone);
  const ms = typeof at === "number" ? at : realStamp(at) ? stampMs(at) : null;
  if (ms === null) return <>{at}</>;
  const utc = new Date(ms).toISOString();
  return <time dateTime={utc} title={utc}>{ownerTime(ms, timezone)}</time>;
}
