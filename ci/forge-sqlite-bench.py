#!/usr/bin/env python3
"""Write throughput of SQLite as the forge configures it (docs/install-profiles.md, Forge).

The forge's install profile sets `SQLITE_JOURNAL_MODE = WAL` and a 30 s busy timeout.
This measures, on the host that runs it, how many write transactions per second that
database takes when one process writes, and when several write at once, with the
strictest durability (`synchronous=FULL`: each commit reaches the disk). One transaction
here stands for one API write of the forge (a comment, a label, a pull request): a few
rows. It measures the SQLite engine, not the forge: the forge's own numbers come from its
integration tier.

    python3 -I ci/forge-sqlite-bench.py DIR [--seconds 5] [--writers 1,4,16]

DIR is where the scratch database is made (the filesystem the forge's data will be on).
Prints one JSON line per case.
"""

import argparse
import json
import multiprocessing
import os
import sqlite3
import statistics
import tempfile
import time

SCHEMA = """
create table issue (id integer primary key, title text, state text);
create table comment (id integer primary key, issue integer, body text, at real);
create table action (id integer primary key, issue integer, kind text, at real);
"""


def connect(path):
    db = sqlite3.connect(path, timeout=30, isolation_level=None)
    db.execute("pragma journal_mode=wal")
    db.execute("pragma synchronous=full")
    db.execute("pragma fullfsync=1")  # macOS: F_FULLFSYNC; its fsync alone does not reach the disk
    db.execute("pragma busy_timeout=30000")
    return db


def writer(path, seconds, out):
    db = connect(path)
    latencies = []
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        t0 = time.monotonic()
        db.execute("begin immediate")
        cur = db.execute("insert into issue(title, state) values (?, 'open')", ("t" * 60,))
        issue = cur.lastrowid
        db.execute("insert into comment(issue, body, at) values (?, ?, ?)", (issue, "c" * 400, t0))
        db.execute("insert into action(issue, kind, at) values (?, 'comment', ?)", (issue, t0))
        db.execute("commit")
        latencies.append(time.monotonic() - t0)
    out.put(latencies)


def case(directory, writers, seconds):
    path = os.path.join(directory, f"bench-{writers}.db")
    for suffix in ("", "-wal", "-shm"):
        try:
            os.remove(path + suffix)
        except FileNotFoundError:
            pass
    db = connect(path)
    db.executescript(SCHEMA)
    db.close()
    out = multiprocessing.Queue()
    procs = [multiprocessing.Process(target=writer, args=(path, seconds, out)) for _ in range(writers)]
    start = time.monotonic()
    for p in procs:
        p.start()
    lat = []
    for _ in procs:
        lat.extend(out.get())
    for p in procs:
        p.join()
    elapsed = time.monotonic() - start
    lat.sort()
    p99 = lat[min(len(lat) - 1, int(len(lat) * 0.99))]
    return {
        "writers": writers,
        "seconds": round(elapsed, 1),
        "transactions": len(lat),
        "per_second": round(len(lat) / elapsed, 1),
        "median_ms": round(statistics.median(lat) * 1000, 2),
        "p99_ms": round(p99 * 1000, 2),
        "max_ms": round(lat[-1] * 1000, 2),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("dir")
    ap.add_argument("--seconds", type=float, default=5)
    ap.add_argument("--writers", default="1,4,16")
    a = ap.parse_args()
    with tempfile.TemporaryDirectory(dir=a.dir) as d:
        print(json.dumps({"sqlite": sqlite3.sqlite_version}))
        for n in (int(x) for x in a.writers.split(",")):
            print(json.dumps(case(d, n, a.seconds)), flush=True)


if __name__ == "__main__":
    main()
