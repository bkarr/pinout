"""What the three programs share: pinout's channel, the shared objects, and
the layout of a request's entry in the map."""

import json
import os
import select
import socket
import sys
import time

# The fields of an entry of the request map. The key is the request's token,
# which is all that goes through the queues.
STATE, METHOD, URL, HEADERS, BODY_LEN, BODY, STATUS, OUTPUT = range(8)

# A field of a map entry cannot be empty, so an empty body or output is
# stored as this. BODY_LEN tells an empty body from one that is a dash.
NOTHING = b"-"


def new_entry(method, url, headers, body):
    """The entry of a request that nobody has looked at yet."""
    from pyshr import SHType
    return ["new", method, url, (SHType.JSON_T, json.dumps(headers)),
            len(body), body or NOTHING, 0, NOTHING]


def headers_of(entry):
    """The headers as [name, value] pairs, in order, doubled ones too."""
    return json.loads(entry[HEADERS][1])


def body_of(entry):
    return entry[BODY] if entry[BODY_LEN] else b""


def error(message):
    return json.dumps({"error": message}).encode()


def open_output(name):
    """The parser of a setting that names a queue to write to.

    pinout creates its queues before it starts a process, so a name from the
    config can simply be opened. But a setting can also be typed by an
    operator, and pyshr creates a queue that does not exist: after a typing
    error, requests would go to a queue that nobody reads."""
    from pyshr import SharedQueue, SQMode
    if not SharedQueue.is_valid(name):
        raise ValueError(f"there is no queue {name}")
    return SharedQueue(name, SQMode.WRITE_ONLY)


def finish(requests, token, item, state, status, output=None):
    """Writes a program's result into the entry it read. False if the entry
    is gone or has changed: the web process gave the request up meanwhile,
    and nobody waits for the result."""
    from pyshr import ShareConflict
    entry = list(item.value)
    entry[STATE] = state
    entry[STATUS] = status
    entry[OUTPUT] = output or NOTHING
    try:
        requests.updatev(token, entry, item.token)
        return True
    except (KeyError, ShareConflict):
        return False


def send_token(queue, token):
    """Passes a token on. The queues hold more tokens than the web process
    has requests open, so a full one means that the next program is stuck.
    The request then times out, and the web process answers 504."""
    from pyshr import ShareException
    try:
        queue.addv_timedwait([token], 1.0)
    except ShareException as e:
        print(f"{token} dropped: {e}", file=sys.stderr, flush=True)


class Channel:
    """pinout's line protocol for managed processes, on the socket that
    PINOUT_FD names (docs/GUIDE.md, section 10).

    `parsers` has a function for each setting. It turns the text into the
    value the program uses, and raises ValueError for a bad one, which is
    then refused, so the old value stays."""

    def __init__(self, parsers):
        self.sock = socket.socket(fileno=int(os.environ["PINOUT_FD"]))
        self.parsers = parsers
        self.settings = {}
        self.stopping = False
        self.closed = False
        self.buf = b""
        self.send("hello 1 ready ping stop")
        while True:                     # welcome, then every setting
            word, _, rest = self._line().partition(" ")
            if word == "reject":
                sys.exit(f"pinout refused this process: {rest}")
            if word == "setting":
                name, _, value = rest.partition(" ")
                try:
                    self._apply(name, value)
                except ValueError as e:
                    sys.exit(f"setting {name}: {e}")
            if word == "settings-end":
                break
        missing = set(parsers) - set(self.settings)
        if missing:
            sys.exit(f"settings missing: {' '.join(sorted(missing))}")

    def fileno(self):
        return self.sock.fileno()

    def send(self, line):
        self.sock.sendall((line + "\n").encode())

    def _line(self):
        while b"\n" not in self.buf:
            data = self.sock.recv(65536)
            if not data:
                sys.exit("pinout closed the channel")
            self.buf += data
        line, _, self.buf = self.buf.partition(b"\n")
        return line.decode()

    def _apply(self, name, value):
        if name not in self.parsers:
            raise ValueError("there is no such setting")
        old = self.settings.get(name)
        self.settings[name] = self.parsers[name](value)
        if hasattr(old, "close"):       # a queue that is no longer used
            old.close()

    def poll(self):
        """Handles what pinout has sent, without waiting. Afterwards
        `stopping` is true if this process should finish."""
        while select.select([self.sock], [], [], 0)[0]:
            data = self.sock.recv(65536)
            if not data:                # pinout is gone
                self.stopping = self.closed = True
                return
            self.buf += data
            while b"\n" in self.buf:
                line, _, self.buf = self.buf.partition(b"\n")
                self._handle(line.decode())

    def _handle(self, line):
        word, _, rest = line.partition(" ")
        if word == "ping":
            self.send(f"pong {rest}")
        elif word == "stop":
            self.stopping = True
        elif word == "set":
            ident, _, rest = rest.partition(" ")
            name, _, value = rest.partition(" ")
            try:
                self._apply(name, value)
                self.send(f"ack {ident}")
            except ValueError as e:
                self.send(f"nack {ident} {e}")
        # Any other message is from a newer pinout, and is ignored.

    def report(self, status, **metrics):
        self.send(f"status {status}")
        self.send("metric " + " ".join(f"{k}={v}" for k, v in metrics.items()))


def work(channel, queue, handle, report):
    """The life of a validator or a pricer: takes tokens until told to stop.

    Any number of processes can wait on one queue, and each token goes to
    one of them. Messages from pinout are looked at between two tokens, so
    a setting never changes in the middle of a request, a stop never loses
    one, and a process that hangs in a request does not answer pings."""
    channel.send("ready")
    reported = 0.0
    while True:
        channel.poll()
        if channel.stopping:
            break
        item = queue.remove_timedwait(0.2)
        if item:
            handle(item[0])
        if time.monotonic() - reported >= 1.0:
            reported = time.monotonic()
            report()


# Parsers for settings.

def whole(low, high):
    def parse(text):
        n = int(text)
        if not low <= n <= high:
            raise ValueError(f"not from {low} to {high}")
        return n
    return parse


def switch(text):
    if text not in ("true", "false"):
        raise ValueError("not true or false")
    return text == "true"
