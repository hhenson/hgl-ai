// What proves that a request is from the console's own page. A browser sends the session's
// cookie to every port of the host name, but keeps this storage for one origin, port included.

const KEY = "hgl_v3_page_key";
const TICKET = "hgl_v3_ticket";
const PROBE = "hgl_v3_probe";

function keep(name, value) {
  try {
    localStorage.setItem(name, value);
    if (localStorage.getItem(name) === value) return;
  } catch { /* It refuses. */ }
  throw new Error("the browser must keep site data for this page. Allow that in its settings, then sign in again.");
}

/** Refuse a browser that keeps nothing for this page, before it is given a session that it
 *  could not use. */
export function mustKeep() {
  keep(PROBE, "1");
  localStorage.removeItem(PROBE);
}

/** Keep the session's page key, which the answer to a sign-in gives once. */
export function keepPageKey(key) {
  if (!key) throw new Error("the console's answer has no page key. Sign in again.");
  keep(KEY, key);
}
/** Delete the page key `key`, of the session that was signed out, and never a newer one. */
export function dropPageKey(key) {
  if (pageKey() === key) localStorage.removeItem(KEY);
}

/** The page key, or null. It is read each time: another tab may have signed in anew. */
export function pageKey() {
  try { return localStorage.getItem(KEY); } catch { return null; /* It keeps nothing for this page. */ }
}

/** `headers` with the page key `key`, if there is one. */
export function withPageKey(headers = {}, key = pageKey()) {
  return key ? { ...headers, "X-HGL-Page-Key": key } : headers;
}

/** The ticket for one more passkey, on its way to the page that registers it in this tab. */
export const keepTicket = (ticket) => sessionStorage.setItem(TICKET, ticket);
export const keptTicket = () => sessionStorage.getItem(TICKET) ?? "";
export const dropTicket = () => sessionStorage.removeItem(TICKET);
