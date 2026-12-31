# Artifact pieces

`build artifact --bytes FROM-TO` requests up to 512 KiB. Older builders
return up to 64 KiB. A tester on the same host can ask for a read-only
copy source instead. Only its first range can get a path.

Each piece of an artifact is a reply that the hub would keep for the age of
its stream. A short answer takes its place once the asker names it as
`taken` in its next request, else after `reply_kept` (hgl-ai#3940). The builder holds
in memory what it still has to free, so a piece costs no document (hgl-ai#6604). A start
recovers nothing: what a builder had not freed when it ended stays for the age of the
stream. In normal work that is, for all askers together,

- **with `taken`** (Tester and Deploy): the pieces that each asks for at once, and those taken
  whose short answer is still on its way, so one or two for each fetch that asks for one
  piece after the other. The last pieces of a fetch are named by no request, so they count
  until their wait and `reply_kept` have ended;
- **without `taken`**: what they asked for within their wait and `reply_kept`, up to the
  whole file.

A piece of 512 KiB takes about 700 KiB there, as base64. This is an estimate, no limit:
pieces whose reply was lost, and short answers that a hub that is away or full does not
take, add up until they are through. A short answer that the hub refuses `reply_refusals` times for
another reason is given up, and its piece stays for the age of the stream too.

The asker makes a transfer right, not the builder's memory of its answers. A piece can be
asked for again at any time under a new ID, with the same bytes, and the asker checks the
whole file at the end. The first answer to a request stays.

The builder keeps what the last 16 builds asked for have packed. So a request for a piece
of one of them that names this host comes from the file alone, without a read of the hub's
records. One that names no host still reads them to find its builder.

A running builder holds a copy of all build records (#6650). Usually a look at it reads only
the records written since the last one. The first look, and one that cannot go on in the same
bucket, reads them all in one stream. The kit gives the builder no new request while it
handles an event, a run or an override, so none of these may read the builds one by one.
