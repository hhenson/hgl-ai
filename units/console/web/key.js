// What proves that a request is from the console's own page. A browser sends the session's
// cookie to every port of the host name, but keeps this storage for one origin, port included.

const KEY = "hgl_v3_page_key";
const TICKET = "hgl_v3_ticket";

/** Keep the session's page key, which the answer to a sign-in gives once. */
export const keepPageKey = (key) => localStorage.setItem(KEY, key);
export const dropPageKey = () => localStorage.removeItem(KEY);

/** `headers` with the page key, if there is one. It is read each time: another tab may have
 *  signed in anew. */
export function withPageKey(headers = {}) {
  const key = localStorage.getItem(KEY);
  return key ? { ...headers, "X-HGL-Page-Key": key } : headers;
}

/** The ticket for one more passkey, on its way to the page that registers it in this tab. */
export const keepTicket = (ticket) => sessionStorage.setItem(TICKET, ticket);
export const keptTicket = () => sessionStorage.getItem(TICKET) ?? "";
export const dropTicket = () => sessionStorage.removeItem(TICKET);
