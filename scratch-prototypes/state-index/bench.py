#!/usr/bin/env python3
"""Times a bucket shaped like `doc_state` on a hub of its own (hgl-ai#7304).

    bench.py NAME --keys N --blocks B --deletes D [--tasks T] [--seconds S] [--no-events]

Starts `nats-server` on a free port with a store under TMPDIR, fills one bucket with
synthetic keys, times requests, and removes the store. One JSON line to stdout.
"""
import argparse, json, os, re, shutil, signal, socket, subprocess, sys, tempfile, threading, time
import urllib.request

# A bucket with a history has blocks of 4 MB, and most of one is gone when its rows are
# written again. The fill makes blocks of the server's least size in their place, so that
# many of them do not need a hundred GB: the size comes from a limit that is then lifted.
BLOCK = 32_000
HOT = 7_000


class Client:
    def __init__(self, port):
        self.s = socket.create_connection(("127.0.0.1", port))
        self.s.settimeout(300)
        self.r = self.s.makefile("rb")
        self.r.readline()
        self.inbox = f"_INBOX.{os.getpid()}.{id(self)}"
        self.n = 0
        self.s.sendall(b'CONNECT {"verbose":false,"pedantic":false,"headers":true,"no_responders":true}\r\n'
                       + f"SUB {self.inbox}.* 1\r\nPING\r\n".encode())
        while self.r.readline() != b"PONG\r\n":
            pass

    def read(self):
        """The next message: its subject and its body, headers cut off."""
        while True:
            line = self.r.readline()
            if line.startswith(b"MSG"):
                f = line.split()
                return f[1].decode(), self.r.read(int(f[-1]) + 2)[:-2]
            if line.startswith(b"HMSG"):
                f = line.split()
                return f[1].decode(), self.r.read(int(f[-1]) + 2)[int(f[-2]):-2]
            if line == b"PING\r\n":
                self.s.sendall(b"PONG\r\n")
            elif line.startswith(b"-ERR") or not line:
                raise RuntimeError(line)

    def ask(self, subject, body=b""):
        self.n += 1
        to = f"{self.inbox}.{self.n}"
        self.s.sendall(f"PUB {subject} {to} {len(body)}\r\n".encode() + body + b"\r\n")
        while True:
            at, got = self.read()
            if at == to:
                return json.loads(got) if got else {}

    def api(self, what, body=None):
        got = self.ask("$JS.API." + what, json.dumps(body).encode() if body else b"")
        if "error" in got:
            raise RuntimeError(got["error"])
        return got

    def put_all(self, puts, window=1000):
        """Store each (key, body), with a bounded number not yet confirmed."""
        out, buf = 0, []
        for key, body in puts:
            buf.append(f"PUB $KV.b.{key} {self.inbox}.p {len(body)}\r\n".encode() + body + b"\r\n")
            if len(buf) == window or sum(map(len, buf[-1:])) * len(buf) > 4_000_000:
                self.s.sendall(b"".join(buf))
                out += len(buf)
                buf = []
                while out > window:
                    assert b'"error"' not in self.read()[1]
                    out -= 1
        self.s.sendall(b"".join(buf))
        for _ in range(out + len(buf)):
            assert b'"error"' not in self.read()[1]


def puts(a):
    """Events and tasks spread evenly over the blocks. What fills a block, or gives
    deletes, is a few keys written again and again, as the picture and the rows are."""
    big, small = b"\0" * HOT, b"{}"
    fill = a.blocks * BLOCK // HOT
    event = json.dumps({"message": "x" * a.size}).encode()
    parts = max(fill, a.deletes, a.keys, a.tasks, 1)
    done = dict.fromkeys(("fill", "del", "event", "task"), 0)
    for i in range(1, parts + 1):
        for what, of in (("event", a.keys), ("task", a.tasks), ("fill", fill), ("del", a.deletes)):
            while done[what] < of * i // parts:
                n = done[what] = done[what] + 1
                if what == "event" and not a.no_events:
                    yield f"event.{n:020}", event
                elif what == "task":
                    yield f"task.r.{n}", small
                elif what == "fill":
                    yield f"picture.{n % 8}", big
                elif what == "del":
                    yield f"seat.{n % 50}", small


def reader(c, filt, start=None):
    """Make a reader as the kit does, and give the seconds that the hub took."""
    name = f"r{time.monotonic_ns()}"
    cfg = {"name": name, "ack_policy": "none", "filter_subject": f"$KV.b.{filt}",
           "inactive_threshold": 5_000_000_000, "mem_storage": True, "num_replicas": 1,
           "replay_policy": "instant", "headers_only": True,
           "deliver_policy": "by_start_sequence" if start else "last_per_subject"}
    if start:
        cfg["opt_start_seq"] = start
    began = time.monotonic()
    c.api(f"CONSUMER.CREATE.KV_b.{name}.$KV.b.{filt}",
          {"stream_name": "KV_b", "config": cfg, "action": "create"})
    took = time.monotonic() - began
    c.api(f"CONSUMER.DELETE.KV_b.{name}")
    return took


def ms(times):
    t = sorted(times)
    at = lambda q: round(t[min(len(t) - 1, int(q * len(t)))] * 1000, 2)
    return {"n": len(t), "p50": at(.5), "p99": at(.99), "max": round(t[-1] * 1000, 2)} if t else {}


def info_for(port, seconds, load, prof):
    """STREAM.INFO each 20 ms while `load` runs. A stack of the server at the first slow one."""
    end, stack = time.monotonic() + seconds, []
    asked = [None]

    def repeat(work):
        c = Client(port)
        while time.monotonic() < end:
            work(c)

    def look():
        while time.monotonic() < end and not stack:
            at = asked[0]
            if at and time.monotonic() - at > .2:
                url = f"http://127.0.0.1:{prof}/debug/pprof/goroutine?debug=2"
                stack.append(urllib.request.urlopen(url).read().decode())
            time.sleep(.02)

    threads = [threading.Thread(target=repeat, args=(w,)) for w in load]
    threads.append(threading.Thread(target=look))
    for t in threads:
        t.start()
    c, times = Client(port), []
    while time.monotonic() < end:
        asked[0] = time.monotonic()
        c.api("STREAM.INFO.KV_b")
        times.append(time.monotonic() - asked[0])
        asked[0] = None
        time.sleep(.02)
    for t in threads:
        t.join()
    return ms(times), stack


def held(stack):
    """What the server's goroutines do in the store, most frequent first."""
    seen = {}
    for g in stack.split("\n\n"):
        fns = re.findall(r"server\.\(\*(?:fileStore|msgBlock)\)\.(\w+)", g)
        if fns:
            wait = re.match(r"goroutine \d+ (?:gp=\S+ m=\S+ (?:mp=\S+ )?)?\[([^\],]+)", g)
            key = f"{' < '.join(fns)} [{wait and wait[1]}]"
            seen[key] = seen.get(key, 0) + 1
    return dict(sorted(seen.items(), key=lambda x: -x[1])[:8])


def start(root):
    log = open(f"{root}/log", "w")  # one for each start
    conf = f"{root}/conf"
    with open(conf, "w") as f:
        f.write(f'listen: "127.0.0.1:-1"\nhttp: "127.0.0.1:-1"\nprof_port: 0\nmax_payload: 1MB\n'
                f'jetstream {{ store_dir: "{root}/store", max_file_store: 2TB, sync_interval: "4s" }}\n')
    with socket.create_server(("127.0.0.1", 0)) as s:
        prof = s.getsockname()[1]
    began = time.monotonic()
    p = subprocess.Popen(["nats-server", "-c", conf, "-profile", str(prof)], stdout=log, stderr=log)
    while True:
        with open(f"{root}/log") as f:
            text = f.read()
        port = re.search(r"client connections on 127.0.0.1:(\d+)", text)
        if port and "Server is ready" in text:
            return p, int(port[1]), prof, time.monotonic() - began
        if p.poll() is not None:
            sys.exit(text)
        time.sleep(.05)


def rss(p):
    with open(f"/proc/{p.pid}/status") as f:
        return int(re.search(r"VmRSS:\s+(\d+)", f.read())[1]) // 1024


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("name")
    for flag, usual in (("keys", 0), ("blocks", 0), ("deletes", 0), ("tasks", 5000), ("size", 1000),
                        ("seconds", 8)):
        ap.add_argument(f"--{flag}", type=int, default=usual)
    ap.add_argument("--no-events", action="store_true")
    ap.add_argument("--stack", help="a file for the server's stack at a slow request")
    a = ap.parse_args()
    # Without `dir`, one that cannot be written is passed over for the current directory.
    root = tempfile.mkdtemp(prefix="state-index-", dir=os.environ.get("TMPDIR", "/tmp"))
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    p = None
    try:
        p, port, prof, _ = start(root)
        c = Client(port)
        config = {
            "name": "KV_b", "subjects": ["$KV.b.>"], "max_msgs_per_subject": 5, "storage": "file",
            "retention": "limits", "discard": "new", "allow_direct": True, "deny_delete": True,
            "allow_rollup_hdrs": True, "num_replicas": 1, "max_msg_size": 30000}
        c.api("STREAM.CREATE.KV_b", config | {"max_bytes": 100_000})
        c.api("STREAM.UPDATE.KV_b", config | {"max_bytes": -1})
        began = time.monotonic()
        c.put_all(puts(a))
        out = {"name": a.name, "fill_s": round(time.monotonic() - began)}
        blocks = lambda: sum(f.name.endswith(".blk") for f in os.scandir(files))
        files = f"{root}/store/jetstream/$G/streams/KV_b/msgs"
        time.sleep(10)  # two rounds of the server's sync, which makes the blocks small
        s = c.api("STREAM.INFO.KV_b")["state"]
        out |= {"keys": s["num_subjects"], "messages": s["messages"], "blocks": blocks(),
                "deletes": s.get("num_deleted", 0), "mb": s["bytes"] >> 20, "rss_mb": rss(p)}

        def again():
            # A new process has nothing in memory, as a bucket that nobody read for the
            # two minutes after which the server drops the keys of a block.
            nonlocal p, port, prof
            p.terminate()
            p.wait()
            p, port, prof, took = start(root)
            return took

        took, last = again(), s["last_seq"]
        c = Client(port)
        out |= {"start_s": round(took, 1), "rss_started_mb": rss(p)}
        out["info_idle_ms"], _ = info_for(port, 5, [], prof)
        for name, filt, at in (("task", "task.>", None), ("task_again", "task.>", None),
                               ("event", "event.>", None), ("event_again", "event.>", None),
                               ("task_from_end", "task.>", last - 10), ("task_from_40pct", "task.>", last * 2 // 5)):
            if filt.startswith("task") or not a.no_events:
                out[f"reader_{name}_ms"] = round(reader(c, filt, at) * 1000, 1)
        out["rss_read_mb"] = rss(p)

        def write(c):
            c.ask("$KV.b.seat.1", b"{}")
            time.sleep(.02)

        read = lambda c: reader(c, "task.>")
        again()
        out["info_writer_ms"], _ = info_for(port, a.seconds, [write], prof)
        out["info_readers_ms"], _ = info_for(port, a.seconds, [read] * 3, prof)
        again()
        whole = lambda c: (reader(c, "event.>" if not a.no_events else "task.>"), time.sleep(1))
        out["info_both_ms"], stack = info_for(port, a.seconds, [write, whole], prof)
        if stack:
            out["slow_in"] = held(stack[0])
            if a.stack:
                with open(a.stack, "w") as f:
                    f.write(stack[0])
        out["rss_end_mb"] = rss(p)
        print(json.dumps(out), flush=True)
    finally:
        if p:
            p.kill()
            p.wait()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
