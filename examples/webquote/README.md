# webquote: a web service in Python

A web service that quotes prices, made of three Python programs that pinout
runs and [pyshr](https://github.com/bkarr/pyshr) connects. It shows how to

- wait for HTTP clients and for a libshr queue in **one epoll loop**;
- pass a request on by a **token**, while its data stays in a map;
- write **managed processes** in Python, whose settings change while they run;
- let the number of processes **follow the number of CPUs**.

```
client ⇄ web ──► validate_q ──► validator × N ──► valid_q ──► pricer × N
          ▲                          │ refused                    │
          └───────── response_q ◄────┴────────────────────────────┘
```

| File | |
|---|---|
| `app.toml` | the pinout config |
| `web.py` | the HTTP server |
| `validator.py` | checks a request: form, signature, contents |
| `pricer.py` | works out the quote |
| `common.py` | pinout's channel, and the map entry of a request |
| `catalog.toml` | the products, which pinout loads into a map |
| `client.py` | a client that signs requests, and a load generator |
| `test_webquote.py` | the tests |

## Run it

It needs pinout, Python 3 (tested with 3.12), and pyshr 0.7 or later, which
has libshr's maps. These commands put pyshr into a directory of its own,
with libshr built in, so nothing on the system changes. They start at the
top of pinout's repository, with pyshr's next to it. `LIBSHR_DIR` is the
libshr that pinout was built with (`cargo xtask libshr` prints it).

```sh
PYSHR_LIBSHR_INCLUDE=$LIBSHR_DIR/include PYSHR_LIBSHR_STATIC=$LIBSHR_DIR/lib/libshr.a \
    pip install --target /tmp/webquote-py ../pyshr
export PYTHONPATH=/tmp/webquote-py
export WEBQUOTE_KEY=$(openssl rand -hex 16)
pinout run examples/webquote/app.toml here=$PWD/examples/webquote
```

If pyshr is in a virtual environment instead, add `python=<its python3>`.

In a second terminal, with the same `WEBQUOTE_KEY`:

```sh
cd examples/webquote
python3 client.py mug=2 kettle=1            # 200, and the quote
python3 client.py mug=2 gold=1              # 422: there is no gold
curl -i -d '{}' localhost:8080/quote        # 415: curl calls it a form
python3 client.py --load 5 --clients 32 mug=2 kettle=1 crate=3
```

And to change it while it runs:

```sh
pinout status webquote
pinout ctl webquote set pricer tax_rate=0.10      # the next quote has it
pinout ctl webquote set validator max_qty=5
pinout ctl webquote set web access_log=true       # in pinout's log
pinout ctl webquote set pricer tax_rate=7         # refused by the program
pinout map webquote catalog put mug '{"name":"Mug","cents":1500,"grams":350}'
pinout ctl webquote scale pricer 12
pinout ctl webquote restart pricer                # new code, a quarter at a time
pinout ctl webquote tap valid_q unordered         # watch the tokens go by
```

## How a request goes

1. `web.py` reads the request, puts `[state, method, url, headers, body
   length, body, status, output]` into the map `requests` under a new token,
   and puts the token onto `validate_q`.
2. A validator takes the token and checks the entry. If it is bad, it writes
   a status and an error into the entry and puts the token onto
   `response_q`. If it is good, the token goes to `valid_q`.
3. A pricer takes the token, writes the quote and the status 200, and puts
   the token onto `response_q`.
4. `web.py` takes the token, removes the entry and answers the client.

What the validator refuses: other paths than `/quote`, and suspicious ones
(400, 404), other methods (405), doubled headers that matter (400), other
content types (415), a missing, wrong or old signature (401), JSON that is
broken or has a member twice (400), and carts with unknown members or
products, or that are too large (422). A price in the cart is an unknown
member: prices come from the catalog. `web.py` refuses only what it cannot
take apart as HTTP, or what is too long.

The signature is the HMAC-SHA256 of the time, the method, the path and the
body, and is good for a minute. Within that minute a request can be sent
again by whoever sees it, which is harmless for a quote. A service that
changes something should also refuse a signature it has seen. The key is
given to the validators only, and not to the process that faces the network.
There is no TLS: put a proxy in front to serve a network.

## How it scales

`app.toml` starts one process for each CPU:

| CPUs | web | validators | pricers |
|---|---|---|---|
| 1 or 2 | 1 | 1 | 1 |
| 4 | 1 | 1 | 2 |
| 8 | 1 | 1 | 6 |
| 64 | 1 | 8 | 55 |

The number comes from `nproc`, when pinout starts. `nproc` knows of CPUs that
pinout may not use (`taskset`, a cpuset), but may not know of a limit on CPU
*time*, such as `docker run --cpus=2`. Give the number then: `cores=2`.
`validators=` and `pricers=` set each by itself.

Any number of validators and pricers can wait on one queue, and libshr gives
each token to one of them. On a machine with 8 CPUs, with the load generator
on the same machine and a cart of 39 kg:

| pricers | quotes per second |
|---|---|
| 1 | 133 |
| 2 | 263 |
| 4 | 457 |
| 6 | 684 |

**The web process does not scale this way**, and sets the limit in the end. It
is one process, because libshr sends the signal for arrivals on a queue to
one process only. In the same place it reached about 6,200 requests per
second, with carts that cost almost nothing to price, and then used a whole
CPU. With the heavy cart above that is as much as about 50 pricers can do.
More web processes would each need a response queue of their own, named in
the entry, and would share the port with `SO_REUSEPORT`.

## What can go wrong, and what then

| | |
|---|---|
| A backend is killed with a request in hand | The token is lost. The client gets a 504 after `request_timeout`, and pinout starts a new process. |
| The answer comes after the 504, or the client has left | The entry is gone, so whoever has the token drops it. |
| More requests than `max_open`, or a full map or queue | 503, at once. The map has `when_full = "fail"`: by default it would evict other requests. |
| The web process is killed | Its clients lose their connections. The next one clears the map and the response queue. |
| The web process is restarted | It answers what is open first. For a moment, new connections are refused. |
| A signal for an arrival is missed | `web.py` looks at the queue in every round of its loop, four times a second at least. |
| A program hangs | It no longer answers pinout's pings, and is replaced within about 20 seconds. |

## Tests

```sh
PINOUT=$(command -v pinout) python3 examples/webquote/test_webquote.py
```

This needs the same `PYTHONPATH`, takes about ten seconds, and tries all of the above on a running
application, except a hang and a missed signal. pinout's own tests check
`app.toml`, but do not run these, because they need pyshr.
