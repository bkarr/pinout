#!/usr/bin/env python3
"""The first program: an HTTP server on one epoll loop.

    web.py <host> <port> <response queue> <request map>

Puts each request into the map under a new token, and the token onto the
validate queue (setting `output`). When the token comes back on the response
queue, the entry has the answer. This program only knows how HTTP is framed;
whether a request makes sense is for the validator to say."""

import os
import re
import select
import signal
import socket
import sys
import time

import common
from common import OUTPUT, STATUS

MAX_HEAD = 16 * 1024
MAX_URL = 2048
LINGER = 1.0                            # seconds for a client to close first
IDLE = 15.0                             # seconds to send a request, or the next
READABLE, WRITABLE = select.EPOLLIN, select.EPOLLOUT
GONE = select.EPOLLHUP | select.EPOLLERR

REASONS = {
    200: "OK", 400: "Bad Request", 401: "Unauthorized", 404: "Not Found",
    405: "Method Not Allowed", 413: "Content Too Large",
    414: "URI Too Long", 415: "Unsupported Media Type",
    417: "Expectation Failed", 422: "Unprocessable Content",
    431: "Request Header Fields Too Large", 500: "Internal Server Error",
    501: "Not Implemented", 503: "Service Unavailable", 504: "Gateway Timeout",
}
EXTRA = {
    401: "WWW-Authenticate: HMAC-SHA256\r\n",
    405: "Allow: POST\r\n",
    503: "Retry-After: 1\r\n",
}

REQUEST_LINE = re.compile(rb"([A-Z]{1,16}) (/[\x21-\x7e]*) HTTP/1\.([01])")
HEADER = re.compile(rb"([!#$%&'*+.^_`|~0-9A-Za-z-]+):[ \t]*(.*?)[ \t]*")
CONTROL = re.compile(rb"[\x00-\x08\x0a-\x1f\x7f]")


class HttpError(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status


def parse(buf, max_body):
    """The first request in buf, as (method, url, headers, body, keep_alive,
    bytes used), or None if it is not all there yet. HttpError if it is no
    request, or one that this server does not take. It is strict where a
    lenient reading could differ from that of a proxy in front."""
    end = buf.find(b"\r\n\r\n")
    if end < 0 or end > MAX_HEAD:
        if len(buf) > MAX_HEAD:
            raise HttpError(431, "the request head is too long")
        return None
    first, *rest = bytes(buf[:end]).split(b"\r\n")
    m = REQUEST_LINE.fullmatch(first)
    if not m:
        raise HttpError(400, "the request line is not valid")
    if len(m[2]) > MAX_URL:
        raise HttpError(414, "the url is too long")
    headers = []
    lengths = []
    connection = ""
    for line in rest:
        h = HEADER.fullmatch(line)
        if not h or CONTROL.search(line):
            raise HttpError(400, "a header is not valid")
        name, value = h[1].decode(), h[2].decode("latin-1")
        headers.append([name, value])
        name = name.lower()
        if name == "content-length":
            lengths.append(value)
        elif name == "transfer-encoding":
            raise HttpError(501, "send a content-length")
        elif name == "expect":
            raise HttpError(417, "expect is not supported")
        elif name == "connection":
            connection = value.lower()
    length = 0
    if lengths:
        if len(lengths) > 1 or not re.fullmatch(r"[0-9]{1,18}", lengths[0]):
            raise HttpError(400, "the content-length is not valid")
        length = int(lengths[0])
    if length > max_body:
        raise HttpError(413, f"the body is longer than {max_body} bytes")
    used = end + 4 + length
    if len(buf) < used:
        return None
    keep_alive = connection != "close" and (m[3] == b"1" or connection == "keep-alive")
    return (m[1].decode(), m[2].decode(), headers, bytes(buf[end + 4:used]),
            keep_alive, used)


def response(status, body, keep_alive, head_only=False):
    head = (f"HTTP/1.1 {status} {REASONS.get(status, 'Unknown')}\r\n"
            f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n"
            f"{EXTRA.get(status, '')}"
            f"Connection: {'keep-alive' if keep_alive else 'close'}\r\n\r\n")
    return head.encode() + (b"" if head_only else body)


class Conn:
    """A client's connection. It has at most one request open at a time, and
    is not read while that is so, which bounds what a client can make this
    process hold."""

    __slots__ = ("sock", "fd", "inbuf", "outbuf", "token", "deadline",
                 "keep_alive", "head_only", "lingering", "events", "line",
                 "started")

    def __init__(self, sock):
        self.sock = sock
        self.fd = sock.fileno()
        self.inbuf = bytearray()
        self.outbuf = b""
        self.token = None               # the open request
        self.deadline = time.monotonic() + IDLE
        self.keep_alive = True
        self.head_only = False
        self.lingering = False          # answered, waiting for its close
        self.events = READABLE
        self.line = "-"                 # for the access log
        self.started = time.monotonic()


class Server:
    def __init__(self, listener, responses, requests, channel):
        self.listener = listener
        self.responses = responses
        self.requests = requests
        self.channel = channel
        self.settings = channel.settings
        self.conns = {}                 # by file descriptor
        self.open = {}                  # connections by token
        self.draining = False
        # A token must not come up again in a later process, because old
        # ones may still be on the queues.
        self.prefix = os.urandom(8).hex()
        self.serial = 0
        self.counts = {"answered": 0, "timed_out": 0, "turned_away": 0}

    def run(self):
        wake, wake_w = socket.socketpair()
        for s in (wake, wake_w, self.listener):
            s.setblocking(False)
        # libshr tells of an arrival with a signal, which epoll cannot see.
        # Python writes the number of each signal it gets to this socket,
        # and epoll does see that. The handler must be there before the
        # queue is told, because the signal would end the process otherwise.
        arrival = signal.SIGRTMIN + 1
        for signo in (arrival, signal.SIGTERM):
            signal.signal(signo, lambda *_: None)
        signal.set_wakeup_fd(wake_w.fileno(), warn_on_full_buffer=False)
        self.responses.listen(arrival)

        self.epoll = select.epoll()
        for f in (wake, self.listener, self.channel):
            self.epoll.register(f, READABLE)
        self.channel.send("ready")
        swept = reported = 0.0
        try:
            while not (self.draining and not self.conns):
                for fd, events in self.epoll.poll(0.25):
                    if fd == wake.fileno():
                        if signal.SIGTERM in wake.recv(4096):
                            self.drain()
                    elif fd == self.channel.fileno():
                        self.channel.poll()
                        if self.channel.stopping:
                            self.drain()
                        if self.channel.closed:
                            self.epoll.unregister(fd)
                    elif fd == self.listener.fileno():
                        self.accept()
                    elif fd in self.conns:
                        self.serve(self.conns[fd], events)
                # In every round, and not only after a signal: a signal is
                # sent only when the queue was empty, and none at all if the
                # sender was killed just before it. So the queue is emptied
                # each time, and looked at four times a second at least.
                self.collect()
                now = time.monotonic()
                if now - swept >= 0.25:
                    swept = now
                    self.sweep(now)
                if now - reported >= 1.0:
                    reported = now
                    self.report()
        finally:
            # Nobody else should get the signal if this pid is used again.
            self.responses.listen(0)

    # Connections

    def accept(self):
        while not self.draining:
            try:
                sock, _ = self.listener.accept()
            except OSError:             # no more, or no descriptor left
                return
            sock.setblocking(False)
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            conn = Conn(sock)
            self.conns[conn.fd] = conn
            self.epoll.register(conn.fd, conn.events)
            if len(self.conns) > self.settings["max_connections"]:
                self.turn_away(conn, "too many connections")

    def serve(self, conn, events):
        if events & GONE:
            self.close(conn)
        elif events & WRITABLE:
            self.write(conn)
        elif events & READABLE:
            try:
                data = conn.sock.recv(65536)
            except BlockingIOError:
                return
            except OSError:
                data = b""
            if not data:
                self.close(conn)
                return
            if conn.lingering:
                return
            conn.inbuf += data
            self.next_request(conn)

    def next_request(self, conn):
        """Starts on the next request, if all of it is there."""
        try:
            found = parse(conn.inbuf, self.settings["max_body"])
        except HttpError as e:
            conn.keep_alive = False     # where the next one starts is unknown
            conn.line = "-"
            conn.started = time.monotonic()
            self.answer(conn, e.status, common.error(str(e)))
            return
        if found is None:
            self.want(conn, READABLE)
            return
        method, url, headers, body, keep_alive, used = found
        del conn.inbuf[:used]
        conn.keep_alive = keep_alive
        conn.head_only = method == "HEAD"
        conn.line = f"{method} {url}"
        conn.started = time.monotonic()
        if len(self.open) >= self.settings["max_open"]:
            self.turn_away(conn, "too many requests")
            return
        self.serial += 1
        token = f"{self.prefix}-{self.serial}"
        from pyshr import ShareException
        try:
            self.requests.addv(token, common.new_entry(method, url, headers, body))
            self.settings["output"].addv([token])
        except ShareException:          # the map or the queue is full
            self.requests.remove(token)
            self.turn_away(conn, "too many requests")
            return
        conn.token = token
        conn.deadline = conn.started + self.settings["request_timeout"]
        self.open[token] = conn
        self.want(conn, 0)

    def turn_away(self, conn, message):
        self.counts["turned_away"] += 1
        conn.keep_alive = False
        self.answer(conn, 503, common.error(message))

    def collect(self):
        """Answers the requests whose tokens have come back."""
        while True:
            item = self.responses.remove()
            if not item:
                return
            token = item[0]
            conn = self.open.pop(token, None)
            entry = self.requests.remove(token)
            if conn is None or entry is None:
                continue                # given up before the answer came
            conn.token = None
            self.answer(conn, entry.value[STATUS], entry.value[OUTPUT])

    def answer(self, conn, status, body):
        self.counts["answered"] += 1
        if self.settings["access_log"]:
            ms = (time.monotonic() - conn.started) * 1000
            print(f"{status} {ms:.1f}ms {conn.line}", flush=True)
        if self.draining:
            conn.keep_alive = False
        conn.outbuf = response(status, body, conn.keep_alive, conn.head_only)
        conn.head_only = False
        conn.deadline = time.monotonic() + IDLE
        self.write(conn)

    def write(self, conn):
        try:
            sent = conn.sock.send(conn.outbuf)
        except BlockingIOError:
            sent = 0
        except OSError:
            self.close(conn)
            return
        conn.outbuf = conn.outbuf[sent:]
        if conn.outbuf:
            self.want(conn, WRITABLE)
        elif conn.keep_alive:
            self.next_request(conn)     # it may have been sent already
        else:
            self.linger(conn)

    def linger(self, conn):
        """Says that nothing more will come, and lets the client close. If
        this side closed while the client was still sending, say a body that
        is too long, the client could lose the answer."""
        try:
            conn.sock.shutdown(socket.SHUT_WR)
        except OSError:
            self.close(conn)
            return
        conn.lingering = True
        conn.inbuf.clear()
        conn.deadline = time.monotonic() + LINGER
        self.want(conn, READABLE)

    def want(self, conn, events):
        if conn.events != events:
            conn.events = events
            self.epoll.modify(conn.fd, events)

    def close(self, conn):
        if conn.token is not None:
            self.give_up(conn)
        del self.conns[conn.fd]
        self.epoll.unregister(conn.fd)
        conn.sock.close()

    def give_up(self, conn):
        """Forgets a request. Whoever has its token finds no entry."""
        del self.open[conn.token]
        self.requests.remove(conn.token)
        conn.token = None

    # Housekeeping

    def sweep(self, now):
        for conn in list(self.conns.values()):
            if now < conn.deadline:
                continue
            if conn.token is None:      # too slow to send or to read
                self.close(conn)
            else:
                self.give_up(conn)
                self.counts["timed_out"] += 1
                self.answer(conn, 504, common.error("no answer in time"))

    def drain(self):
        """Takes no new connection, and answers what is open."""
        if self.draining:
            return
        self.draining = True
        self.epoll.unregister(self.listener)
        self.listener.close()
        for conn in list(self.conns.values()):
            if conn.token is None and not conn.outbuf and not conn.lingering:
                self.close(conn)

    def report(self):
        self.channel.report(
            f"{len(self.conns)} connections, {len(self.open)} requests open",
            connections=len(self.conns), open=len(self.open), **self.counts)


def main():
    from pyshr import SharedMap, SharedQueue, SQMode
    host, port, response_name, map_name = sys.argv[1:]
    responses = SharedQueue(response_name, SQMode.READ_ONLY)
    requests = SharedMap(map_name)
    # What an earlier web process left behind. Its clients are gone.
    while responses.remove():
        pass
    for token in list(requests.keys()):
        requests.remove(token)
    channel = common.Channel({
        "output": common.open_output,
        "request_timeout": common.whole(1, 3600),
        "max_open": common.whole(1, 100_000),
        "max_connections": common.whole(1, 100_000),
        "max_body": common.whole(1, 16 << 20),
        "access_log": common.switch,
    })
    listener = socket.create_server((host, int(port)), backlog=1024)
    print(f"listening on {host}:{port}", flush=True)
    Server(listener, responses, requests, channel).run()


if __name__ == "__main__":
    main()
