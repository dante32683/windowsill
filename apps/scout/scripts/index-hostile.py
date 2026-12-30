"""A hostile client for the ScoutIndex service's pipe (stage 3, apps/scout/index/docs/plan.md step 6).

Runs four attacks at once for --seconds: garbage bytes, a header claiming an oversized payload, slow-loris
connections that dribble a header one byte at a time, and rapid connect-and-close (1,000 by default). It prints
what the server did with each. Run real clients beside it (the `service` example) to see that they keep getting
answers, and read the service's memory before and after with `scout-index status`.

    python index-hostile.py [--pipe NAME] [--seconds S] [--rapid N] [--loris N]

Run it as another account (a SYSTEM scheduled task, say) to check that one account can't shut out another:
the server caps instances per client SID (`PER_USER_INSTANCES` in serve.rs). Run as the same user as Scout,
it measures what a same-user process can do, which the plan leaves out of scope.
"""

import argparse
import os
import struct
import threading
import time

PIPE = r"\\.\pipe\ScoutIndex"
# The frame header (protocol/src/frame.rs): magic, version u16, kind u8, flags u8, payload length u32, little-endian.
MAGIC = b"SCIX"
VERSION = 1
KIND_SEARCH = 1
HEADER = "<4sHBBI"
# Windows errors the pipe open can raise: all instances busy, and none listening.
ERROR_PIPE_BUSY = 231
ERROR_FILE_NOT_FOUND = 2
# Python's open() goes through the C runtime, which has no errno for ERROR_PIPE_BUSY and reports EINVAL.
EINVAL = 22
# How long a slow-loris connection waits between bytes; the server's first-request deadline is 1 s.
LORIS_GAP_S = 0.5
GARBAGE_BYTES = 64


class Tally:
    def __init__(self):
        self.lock = threading.Lock()
        self.counts = {}

    def add(self, key, n=1):
        with self.lock:
            self.counts[key] = self.counts.get(key, 0) + n

    def most(self, key, n):
        with self.lock:
            self.counts[key] = max(self.counts.get(key, 0), n)


def connect(pipe, tally, attack):
    """The pipe opened for reading and writing, or None when the server refused (counted)."""
    try:
        return open(pipe, "r+b", buffering=0)
    except OSError as e:
        code = getattr(e, "winerror", None)
        busy = code == ERROR_PIPE_BUSY or (code is None and e.errno == EINVAL)
        reason = "all instances busy" if busy else f"{type(e).__name__} {code or e.errno}"
        tally.add(f"{attack}: open refused ({reason})")
        return None


def read_reply(f):
    """Bytes the server sent before it closed the connection."""
    got = b""
    try:
        while chunk := f.read(4096):
            got += chunk
    except OSError:
        pass
    return got


def garbage(pipe, until, tally):
    while time.time() < until:
        f = connect(pipe, tally, "garbage")
        if f is None:
            time.sleep(0.01)
            continue
        with f:
            try:
                f.write(os.urandom(GARBAGE_BYTES))
            except OSError:
                tally.add("garbage: write failed")
                continue
            reply = read_reply(f)
            tally.add("garbage: closed by server" + (" after a reply" if reply else " without a reply"))


def oversized(pipe, until, tally):
    while time.time() < until:
        f = connect(pipe, tally, "oversized")
        if f is None:
            time.sleep(0.01)
            continue
        with f:
            try:
                f.write(struct.pack(HEADER, MAGIC, VERSION, KIND_SEARCH, 0, 0xFFFF_FFFF))
            except OSError:
                tally.add("oversized: write failed")
                continue
            reply = read_reply(f)
            tally.add("oversized: closed by server" + (" after a reply" if reply else " without a reply"))
        time.sleep(0.05)


def loris(pipe, until, tally):
    header = struct.pack(HEADER, MAGIC, VERSION, KIND_SEARCH, 0, 16)
    while time.time() < until:
        f = connect(pipe, tally, "slow-loris")
        if f is None:
            time.sleep(0.05)
            continue
        opened = time.time()
        with f:
            try:
                for b in header:
                    f.write(bytes([b]))
                    time.sleep(LORIS_GAP_S)
                    if time.time() >= until:
                        tally.add("slow-loris: still open when the run ended")
                        break
                else:
                    tally.add("slow-loris: wrote the whole header (server kept it open)")
            except OSError:
                tally.add("slow-loris: dropped by server")
                tally.most("slow-loris: longest held before the drop (s)", round(time.time() - opened, 1))


def rapid(pipe, count, tally):
    started = time.time()
    for _ in range(count):
        f = connect(pipe, tally, "rapid")
        if f is not None:
            f.close()
            tally.add("rapid: connected and closed")
    tally.add("rapid: seconds for all", round(time.time() - started, 2))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--pipe", default=PIPE)
    ap.add_argument("--seconds", type=float, default=30)
    ap.add_argument("--rapid", type=int, default=1000)
    ap.add_argument("--loris", type=int, default=6, help="slow-loris connections held at once")
    a = ap.parse_args()
    tally = Tally()
    until = time.time() + a.seconds
    threads = [threading.Thread(target=garbage, args=(a.pipe, until, tally)),
               threading.Thread(target=oversized, args=(a.pipe, until, tally)),
               threading.Thread(target=rapid, args=(a.pipe, a.rapid, tally))]
    threads += [threading.Thread(target=loris, args=(a.pipe, until, tally)) for _ in range(a.loris)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    for key in sorted(tally.counts):
        print(f"{key}: {tally.counts[key]}")


if __name__ == "__main__":
    main()
