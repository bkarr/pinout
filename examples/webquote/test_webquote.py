#!/usr/bin/env python3
"""Tests of the web quote example.

    python3 examples/webquote/test_webquote.py

The first classes test functions and need only Python. `Service` runs the
application, and needs pyshr and pinout (PINOUT names the binary, else it
is looked for on the PATH). It is skipped if one of them is missing."""

import http.client
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from decimal import Decimal
from pathlib import Path

import pricer
import validator
import web
from client import ask, headers_for

HERE = Path(__file__).resolve().parent
KEY = b"0123456789abcdef-test"
PINOUT = os.environ.get("PINOUT") or shutil.which("pinout")
try:
    import pyshr
    PYSHR = hasattr(pyshr, "SharedMap")
except ImportError:
    PYSHR = False

CATALOG = {"mug": {"name": "Mug", "cents": 1250, "grams": 350},
           "crate": {"name": "Crate", "cents": 990, "grams": 12500}}
LIMITS = {"max_items": 3, "max_qty": 10, "max_grams": 100_000, "max_age": 60}


class Parse(unittest.TestCase):
    def status(self, data, max_body=100):
        try:
            return web.parse(bytearray(data), max_body)
        except web.HttpError as e:
            return e.status

    def test_a_request_in_pieces(self):
        whole = b"POST /quote HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\n\r\nabcGET"
        for n in range(len(whole) - 3):
            self.assertIsNone(self.status(whole[:n]), n)
        method, url, headers, body, keep_alive, used = self.status(whole)
        self.assertEqual((method, url, body, keep_alive, used),
                         ("POST", "/quote", b"abc", True, len(whole) - 3))
        self.assertEqual(headers, [["Host", "a"], ["Content-Length", "3"]])

    def test_keep_alive(self):
        for version, header, keep in ((1, "", True), (1, "Connection: close\r\n", False),
                                      (0, "", False), (0, "Connection: keep-alive\r\n", True)):
            got = self.status(f"GET / HTTP/1.{version}\r\n{header}\r\n".encode())
            self.assertEqual(got[4], keep, (version, header))

    def test_what_is_refused(self):
        for status, data in (
            (400, b"GET / HTTP/2\r\n\r\n"),
            (400, b"GET  / HTTP/1.1\r\n\r\n"),
            (400, b"GET http://a/ HTTP/1.1\r\n\r\n"),
            (400, b"GET / HTTP/1.1\nHost: a\r\n\r\n"),
            (400, b"GET / HTTP/1.1\r\nHost : a\r\n\r\n"),
            (400, b"GET / HTTP/1.1\r\nA: b\r\n folded\r\n\r\n"),
            (400, b"GET / HTTP/1.1\r\nA: b\x00c\r\n\r\n"),
            (400, b"GET / HTTP/1.1\r\nA: b\nC: d\r\n\r\n"),
            (400, b"POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\na"),
            (400, b"POST / HTTP/1.1\r\nContent-Length: +1\r\n\r\na"),
            (400, b"POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\na"),
            (413, b"POST / HTTP/1.1\r\nContent-Length: 101\r\n\r\n"),
            (414, b"GET /" + b"a" * web.MAX_URL + b" HTTP/1.1\r\n\r\n"),
            (417, b"POST / HTTP/1.1\r\nExpect: 100-continue\r\n\r\n"),
            (431, b"GET / HTTP/1.1\r\nA: " + b"a" * web.MAX_HEAD),
            (501, b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"),
        ):
            self.assertEqual(self.status(data), status, data[:60])


class Check(unittest.TestCase):
    NOW = 1_800_000_000

    def verdict(self, body, method="POST", url="/quote", headers=None, change=()):
        if not isinstance(body, bytes):
            body = json.dumps(body).encode()
        if headers is None:
            headers = {"Host": "a", **headers_for(KEY, body, self.NOW, method, url)}
        headers = [[k, v] for k, v in headers.items()] + list(change)
        try:
            validator.check(method, url, headers, body, CATALOG.get, KEY, LIMITS, self.NOW)
        except validator.Refused as e:
            return e.status
        return 0

    def test_a_good_cart(self):
        self.assertEqual(self.verdict({"items": [{"sku": "mug", "qty": 2}]}), 0)

    def test_carts(self):
        mug = {"sku": "mug", "qty": 1}
        for status, body in (
            (400, b""), (400, b"{"), (400, b"\xff"), (400, b"[" * 60_000),
            (400, b'{"items": [], "items": []}'), (400, b'{"items": NaN}'),
            (422, []), (422, {}), (422, {"items": []}), (422, {"items": {}}),
            (422, {"items": [mug], "total": 1}),
            (422, {"items": [{**mug, "price": 1}]}),
            (422, {"items": [{"sku": "mug"}]}),
            (422, {"items": [{"sku": 1, "qty": 1}]}),
            (422, {"items": [{"sku": "MUG", "qty": 1}]}),
            (422, {"items": [{"sku": "gold", "qty": 1}]}),
            (422, {"items": [mug, mug]}), (422, {"items": [mug] * 4}),
            (422, {"items": [{"sku": "crate", "qty": 9}]}),
            *((422, {"items": [{"sku": "mug", "qty": q}]})
              for q in (0, -1, 11, 1.0, "1", True, None)),
        ):
            self.assertEqual(self.verdict(body), status, body[:60] if isinstance(body, bytes) else body)

    def test_the_request_around_it(self):
        cart = {"items": [{"sku": "mug", "qty": 1}]}
        body = json.dumps(cart).encode()
        for status, url in ((404, "/"), (404, "/quote/"), (404, "/quote?a=1"),
                            (400, "/../quote"), (400, "//quote"), (400, "/%71uote")):
            self.assertEqual(self.verdict(cart, url=url), status, url)
        self.assertEqual(self.verdict(cart, method="GET"), 405)
        good = {"Host": "a", **headers_for(KEY, body, self.NOW)}
        for status, change in (
            (400, {"Host": None}), (415, {"Content-Type": "text/plain"}),
            (401, {"X-Signature": None}), (401, {"X-Signature": "0" * 64}),
            (401, {"X-Signature": "\xe9"}), (401, {"X-Timestamp": None}),
            (401, {"X-Timestamp": str(self.NOW - 1)}),
            (401, headers_for(b"another key 12345", body, self.NOW)),
            (401, headers_for(KEY, body, self.NOW - 61)),
            (401, headers_for(KEY, body, self.NOW + 61)),
            (401, headers_for(KEY, body + b" ", self.NOW)),
            (0, headers_for(KEY, body, self.NOW - 60)),
        ):
            headers = {k: v for k, v in {**good, **change}.items() if v is not None}
            self.assertEqual(self.verdict(cart, headers=headers), status, change)
        self.assertEqual(self.verdict(cart, change=[["host", "b"]]), 400)


class Price(unittest.TestCase):
    def quote(self, items, tax="0", start=10**9, off="0"):
        cart = {"items": [{"sku": s, "qty": q} for s, q in items]}
        return pricer.price(cart, CATALOG.get, Decimal(tax), start, Decimal(off))

    def test_amounts(self):
        q = self.quote([("mug", 8)], tax="0.07", start=10000, off="0.05")
        # 2800 g: a medium carton and two small ones both cost 9.00.
        self.assertEqual((q["subtotal"], q["discount"], q["shipping"], q["tax"], q["total"]),
                         ("100.00", "5.00", "9.00", "7.28", "111.28"))
        self.assertEqual(self.quote([("mug", 8)], start=10001, off="0.05")["discount"], "0.00")

    def test_cartons_are_the_cheapest(self):
        def slow(grams):
            best = None
            for l in range(5):
                for m in range(8):
                    left = max(0, grams - 25_000 * l - 10_000 * m)
                    c = 1600 * l + 900 * m + 450 * -(-left // 2000)
                    best = c if best is None else min(best, c)
            return best
        holds = {name: h for name, h, _ in pricer.CARTONS}
        for grams in (1, 1999, 2000, 2001, 4000, 4001, 10_001, 25_001, 37_000, 60_123):
            cost, used = pricer.cartons_for(grams)
            self.assertEqual(cost, slow(grams), grams)
            self.assertGreaterEqual(sum(holds[n] * c for n, c in used.items()), grams)

    def test_rates(self):
        self.assertEqual(pricer.rate("0.07"), Decimal("0.07"))
        for bad in ("", "x", "-0.1", "1.1", "nan", "inf"):
            with self.assertRaises(ValueError, msg=bad):
                pricer.rate(bad)


CART = json.dumps({"items": [{"sku": "mug", "qty": 2}]}).encode()
HEAVY = json.dumps({"items": [{"sku": "crate", "qty": 4}]}).encode()


@unittest.skipUnless(PINOUT and PYSHR, "needs pinout and pyshr 0.7 or later")
class Service(unittest.TestCase):
    """One application for all tests. Each leaves it as it was."""

    @classmethod
    def setUpClass(cls):
        with socket.create_server(("127.0.0.1", 0)) as s:
            cls.port = s.getsockname()[1]
        cls.suffix = f"_test{os.getpid()}"
        cls.app = f"webquote{cls.suffix}"
        cls.log = tempfile.TemporaryFile("w+")
        cls.pinout = subprocess.Popen(
            [PINOUT, "run", HERE / "app.toml", f"here={HERE}", f"python={sys.executable}",
             f"port={cls.port}", f"run={cls.suffix}", "cores=4"],
            env={**os.environ, "WEBQUOTE_KEY": KEY.decode()},
            stdout=cls.log, stderr=cls.log)
        try:
            cls.until(lambda: cls.pinout.poll() is not None or
                      cls.status().get("app", {}).get("state") == "running")
            assert cls.pinout.poll() is None
        except AssertionError:
            cls.pinout.kill()
            cls.log.seek(0)
            raise AssertionError(cls.log.read()) from None

    @classmethod
    def tearDownClass(cls):
        try:
            cls.ctl("shutdown")
            code = cls.pinout.wait(30)
            left = [n for n in os.listdir("/dev/shm") if n.endswith(f"_{cls.pinout.pid}")]
            assert (code, left) == (0, []), (code, left)
        finally:
            cls.pinout.kill()
            cls.log.close()

    @staticmethod
    def until(what, seconds=15):
        end = time.monotonic() + seconds
        while not what():
            assert time.monotonic() < end, "it did not happen in time"
            time.sleep(0.05)

    @classmethod
    def status(cls):
        out = subprocess.run([PINOUT, "status", cls.app, "--json"], capture_output=True)
        return json.loads(out.stdout) if out.returncode == 0 else {}

    @classmethod
    def slots(cls, group):
        return [s for stage in cls.status()["stages"] for g in stage["groups"]
                if g["name"] == group for s in g["slots"]]

    @classmethod
    def ctl(cls, *args, ok=True):
        out = subprocess.run([PINOUT, "ctl", cls.app, *args], capture_output=True, text=True)
        assert (out.returncode == 0) == ok, (args, out)
        return out.stdout + out.stderr

    def change(self, group, **settings):
        """Changes settings, and puts them back after the test."""
        old = self.slots_settings(group)
        self.ctl("set", group, *(f"{k}={v}" for k, v in settings.items()))
        self.addCleanup(self.ctl, "set", group, *(f"{k}={old[k]}" for k in settings))

    def slots_settings(self, group):
        out = subprocess.run([PINOUT, "describe", self.app, "--json"], capture_output=True)
        return next(g for s in json.loads(out.stdout)["stages"] for g in s["groups"]
                    if g["name"] == group)["slots"][0]["settings"]

    def entries(self):
        return next(o["count"] for o in self.status()["objects"] if o["logical"] == "requests")

    def connect(self):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=20)
        self.addCleanup(conn.close)
        return conn

    def quote(self, body=CART):
        status, answer = ask(self.connect(), KEY, body)
        return status, json.loads(answer)

    def raw(self, data):
        with socket.create_connection(("127.0.0.1", self.port), timeout=20) as s:
            s.sendall(data)
            answer = b""
            while part := s.recv(65536):
                answer += part
        return answer

    def under_load(self, act, body=HEAVY, clients=6):
        """The statuses that clients get while act() runs."""
        stop, seen, errors = threading.Event(), [], []

        def go():
            try:
                conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=20)
                while not stop.is_set():
                    seen.append(ask(conn, KEY, body)[0])
                conn.close()
            except Exception as e:
                errors.append(e)
        threads = [threading.Thread(target=go) for _ in range(clients)]
        for t in threads:
            t.start()
        try:
            time.sleep(0.3)
            act()
            time.sleep(0.3)
        finally:
            stop.set()
            for t in threads:
                t.join()
        self.assertEqual(errors, [])
        return seen

    def test_a_quote_and_refusals_on_one_connection(self):
        conn = self.connect()
        status, answer = ask(conn, KEY, CART)
        self.assertEqual((status, json.loads(answer)["total"]), (200, "31.57"))
        for status, key, body in ((401, b"wrong key", CART), (400, KEY, b"{"),
                                  (422, KEY, b'{"items": []}'), (400, KEY, b"")):
            got, answer = ask(conn, key, body)
            self.assertEqual(got, status)
            self.assertIn("error", json.loads(answer))
        conn.request("GET", "/quote", headers={"Content-Type": "application/json"})
        answer = conn.getresponse()
        self.assertEqual((answer.status, answer.headers["Allow"]), (405, "POST"))
        answer.read()
        conn.request("HEAD", "/")
        answer = conn.getresponse()
        self.assertEqual((answer.status, answer.read()), (404, b""))
        self.assertEqual(ask(conn, KEY, CART)[0], 200)

    def test_two_requests_sent_at_once(self):
        head = "\r\n".join(f"{k}: {v}" for k, v in headers_for(KEY, CART).items())
        one = f"POST /quote HTTP/1.1\r\nHost: a\r\nContent-Length: {len(CART)}\r\n{head}\r\n"
        answer = self.raw(one.encode() + b"\r\n" + CART +
                          one.encode() + b"Connection: close\r\n\r\n" + CART)
        self.assertEqual(re.findall(rb"HTTP/1.1 (\d+)", answer), [b"200", b"200"])

    def test_the_answer_to_a_body_that_is_too_long_arrives(self):
        for _ in range(20):
            answer = self.raw(b"POST /quote HTTP/1.1\r\nContent-Length: 400000\r\n\r\n" + b"a" * 400_000)
            self.assertTrue(answer.startswith(b"HTTP/1.1 413 "), answer[:40])

    def test_settings_change_while_it_runs(self):
        self.change("pricer", tax_rate="0.10")
        self.assertEqual(self.quote()[1]["total"], "32.45")
        self.change("validator", max_qty=1)
        self.assertEqual(self.quote()[0], 422)

    def test_a_bad_setting_is_refused(self):
        self.ctl("set", "pricer", "tax_rate=2", ok=False)
        self.ctl("set", "validator", "output=no_such_queue", ok=False)
        self.assertFalse(os.path.exists("/dev/shm/no_such_queue"))
        self.assertEqual(self.quote()[1]["total"], "31.57")

    def test_the_catalog_changes_while_it_runs(self):
        def put(cents):
            subprocess.run([PINOUT, "map", self.app, "catalog", "put", "mug",
                            json.dumps({"name": "Mug", "cents": cents, "grams": 350})],
                           check=True, capture_output=True)
        self.addCleanup(put, 1250)
        put(2000)
        self.assertEqual(self.quote()[1]["subtotal"], "40.00")

    def test_no_answer_in_time(self):
        self.change("web", request_timeout=1)
        self.ctl("stop", "pricer")
        try:
            self.assertEqual(self.quote()[0], 504)
            self.assertEqual(self.entries(), 0)
        finally:
            self.ctl("start", "pricer")     # which finds the old token
        self.assertEqual(self.quote()[0], 200)
        self.until(lambda: self.entries() == 0)

    def test_a_client_that_leaves(self):
        self.ctl("stop", "pricer")
        try:
            conn = self.connect()
            conn.request("POST", "/quote", CART, headers_for(KEY, CART))
            self.until(lambda: self.entries() == 1)
            conn.sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\1\0\0\0\0\0\0\0")
            conn.close()
            self.until(lambda: self.entries() == 0)
        finally:
            self.ctl("start", "pricer")

    def test_too_many_requests(self):
        self.change("web", max_open=2, request_timeout=2)
        self.ctl("stop", "pricer")
        try:
            seen = self.under_load(lambda: None, clients=5)
        finally:
            self.ctl("start", "pricer")
        self.assertEqual(set(seen), {503, 504})
        self.assertEqual(self.quote()[0], 200)

    def test_backends_restart_and_scale_under_load(self):
        def act():
            self.ctl("restart", "validator")
            self.ctl("restart", "pricer")
            self.ctl("scale", "pricer", "4")
            self.ctl("scale", "pricer", "2")
        seen = self.under_load(act)
        self.assertEqual(set(seen), {200})

    def test_a_pricer_is_killed(self):
        self.change("web", request_timeout=2)
        restarts = self.slots("pricer")[0]["restarts"]

        def act():
            os.kill(self.slots("pricer")[0]["pid"], signal.SIGKILL)
            self.until(lambda: (s := self.slots("pricer")[0])["restarts"] > restarts
                       and s["state"] == "ready")
        seen = self.under_load(act)
        self.assertLessEqual(set(seen), {200, 504})
        self.assertLessEqual(seen.count(504), 1)    # the one it had in hand
        self.until(lambda: self.entries() == 0)

    def test_the_web_process_is_killed(self):
        self.ctl("stop", "pricer")
        try:
            conn = self.connect()
            conn.request("POST", "/quote", CART, headers_for(KEY, CART))
            self.until(lambda: self.entries() == 1)
            pid = self.slots("web")[0]["pid"]
            os.kill(pid, signal.SIGKILL)
            self.until(lambda: (s := self.slots("web")[0])["state"] == "ready"
                       and s["pid"] != pid)
            self.assertEqual(self.entries(), 0)     # the next one cleans up
        finally:
            self.ctl("start", "pricer")             # which finds the old token
        self.assertEqual(self.quote()[0], 200)

    def test_the_web_process_answers_what_is_open_when_it_stops(self):
        self.ctl("stop", "pricer")
        got = []
        client = threading.Thread(target=lambda: got.append(self.quote()[0]))
        client.start()
        self.until(lambda: self.entries() == 1)
        restart = threading.Thread(target=lambda: self.ctl("restart", "web"))
        restart.start()
        time.sleep(0.5)
        self.ctl("start", "pricer")
        client.join()
        restart.join()
        self.assertEqual(got, [200])
        self.assertEqual(self.quote()[0], 200)

    def test_a_tap_shows_the_tokens(self):
        # The order of tokens does not matter, so `unordered` will do.
        tap = json.loads(self.ctl("tap", "valid_q", "unordered"))
        try:
            queue = pyshr.SharedQueue(tap["queue"], pyshr.SQMode.READ_ONLY)
            self.assertEqual(self.quote()[0], 200)
            self.assertEqual(len(queue.remove_timedwait(5.0)), 1)
            queue.close()
        finally:
            self.ctl("untap", "valid_q", "unordered")
        self.assertEqual(self.quote()[0], 200)


if __name__ == "__main__":
    unittest.main()
