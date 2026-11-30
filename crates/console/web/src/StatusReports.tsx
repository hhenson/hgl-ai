import { useQuery } from "@tanstack/react-query";
import { getReports } from "./api";

export function StatusReports() {
  const reports = useQuery({ queryKey: ["reports"], queryFn: getReports, refetchInterval: 60_000 });
  if (reports.isError) return <p role="alert">Could not read the status reports.</p>;
  if (!reports.data) return <p role="status">Loading status reports…</p>;
  // The authenticated endpoint returns the Status page's escaped, allowlisted HTML.
  return <div className="reports" dangerouslySetInnerHTML={{ __html: reports.data.html }} />;
}
