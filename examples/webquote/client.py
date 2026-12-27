#!/usr/bin/env python3
"""A client that signs its requests, with the key in WEBQUOTE_KEY.

    client.py mug=2 kettle=1              one quote
    client.py --load 5 --clients 32 ...   as many as it can for 5 seconds
"""

import argparse
import http.client
import json
import os
import socket
import sys
import time
from collections import Counter

from validator import sign


def headers_for(key, body, now=None, method="POST", url="/quote"):
    timestamp = str(int(time.time() if now is None else now))
    return {"Content-Type": "application/json", "X-Timestamp": timestamp,
            "X-Signature": sign(key, timestamp, method, url, body)}


def ask(conn, key, body):
    conn.request("POST", "/quote", body, headers_for(key, body))
    answer = conn.getresponse()
    return answer.status, answer.read()


def client(address, key, body, until, out):
    """One client of a load run: asks again as soon as it has an answer."""
    conn = http.client.HTTPConnection(*address, timeout=60)
    conn.connect()
    conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    seen, times = Counter(), []
    while time.time() < until:
        start = time.perf_counter()
        status, _ = ask(conn, key, body)
        times.append(time.perf_counter() - start)
        seen[status] += 1
    os.write(out, json.dumps([seen, times]).encode())


def load(address, key, body, seconds, clients):
    until = time.time() + seconds
    pipes = []
    for _ in range(clients):
        r, w = os.pipe()
        if os.fork() == 0:
            code = 1
            try:
                client(address, key, body, until, w)
                code = 0
            finally:
                os._exit(code)
        os.close(w)
        pipes.append(r)
    seen, times = Counter(), []
    for r in pipes:
        with os.fdopen(r) as f:
            text = f.read()
        if not text:
            sys.exit("a client failed")
        s, t = json.loads(text)
        seen.update(s)
        times += t
    times.sort()
    print(f"{clients} clients, {len(times) / seconds:.0f} requests/s, "
          f"median {times[len(times) // 2] * 1000:.1f} ms, "
          f"99% under {times[len(times) * 99 // 100] * 1000:.1f} ms, "
          f"status {dict(seen)}")


def main():
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("items", nargs="+", metavar="sku=qty")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=8080)
    p.add_argument("--load", type=float, metavar="SECONDS")
    p.add_argument("--clients", type=int, default=16)
    a = p.parse_args()
    key = os.environ.get("WEBQUOTE_KEY", "").encode()
    items = []
    for item in a.items:
        sku, _, qty = item.partition("=")
        items.append({"sku": sku, "qty": int(qty or 1)})
    body = json.dumps({"items": items}).encode()
    if a.load:
        load((a.host, a.port), key, body, a.load, a.clients)
        return
    status, answer = ask(http.client.HTTPConnection(a.host, a.port, timeout=60), key, body)
    print(status, json.dumps(json.loads(answer), indent=2))
    sys.exit(0 if status == 200 else 1)


if __name__ == "__main__":
    main()
