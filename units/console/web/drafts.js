// What belongs to the user at the page: what they wrote, and what became of their last tries.
// Nothing of it is another user's. It knows no element, so node tests it.

/** `storage` gives the tab's storage. It throws where the browser keeps no site data: then all
 *  is in memory until the page is left. */
export function desk(storage) {
  /** What the reader has chosen and written, by question or line. */
  const drafts = {};
  /** What became of the last try, by the same: `busy`, or `why` it failed. */
  const tries = new Map();
  /** Whose it is, by the user's id. */
  let of = null;
  let era = 0;
  try {
    const saved = JSON.parse(storage().getItem("drafts"));
    if (saved?.of) {
      of = saved.of;
      Object.assign(drafts, saved.drafts);
    }
  } catch { /* Nothing is kept. */ }

  function save() {
    try {
      if (Object.keys(drafts).length) storage().setItem("drafts", JSON.stringify({ of, drafts }));
      else storage().removeItem("drafts");
    } catch { /* It stays in memory. */ }
  }

  /** Change the draft `id`, or take it away. */
  function drafted(id, change) {
    if (change) drafts[id] = { ...drafts[id], ...change };
    else delete drafts[id];
    save();
  }

  /** The user is gone: so is what they wrote, and what they sent ends for nobody. */
  function clear() {
    for (const id of Object.keys(drafts)) delete drafts[id];
    tries.clear();
    of = null;
    era += 1;
    save();
  }

  /** The user `id` is signed in. Whether that is another one than whose this was. */
  function belongs(id) {
    if (id === of) return false;
    clear();
    of = id;
    return true;
  }

  /** A try of `key` begins. `holds`: whether its user is still the one at the page. `ended`
   *  says what became of it. After a change of the user only the word that nothing was done
   *  for that reason is said, and not over a try of the next one. */
  function begin(key) {
    const began = era;
    const holds = () => began === era;
    return {
      holds,
      ended(what, e) {
        if (holds() || (e?.changed && !tries.has(key))) tries.set(key, what);
      },
    };
  }

  return { drafts, tries, drafted, clear, belongs, begin };
}
