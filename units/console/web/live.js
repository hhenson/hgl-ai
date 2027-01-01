/** One stream per page. Let the browser retry transient errors, but give even
 * a connection that never opens a deadline. A closed source has one retry. */
export function listen(open, now, later, beat, receive, lost) {
  let current, since;
  function connect() {
    const source = open();
    current = source;
    since = now();
    source.onmessage = (event) => {
      if (source !== current) return;
      since = now();
      receive(JSON.parse(event.data));
    };
    source.onerror = () => {
      if (source !== current) return;
      lost(since);
      if (source.readyState === source.CLOSED) {
        current = null;
        later(connect, 5_000);
      }
    };
  }
  connect();
  return () => {
    if (!current || now() - since <= 3 * beat()) return;
    lost(since);
    const old = current;
    current = null;
    old.close();
    connect();
  };
}
