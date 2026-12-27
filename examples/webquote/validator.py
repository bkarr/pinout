#!/usr/bin/env python3
"""The second program: decides whether a request may be answered.

    validator.py <validate queue> <request map> <catalog map>

Takes tokens from the validate queue. A valid request goes on to the pricer
(setting `output`). A bad one gets its status and an error in its map entry,
and goes straight back to the web process (setting `response`)."""

import hashlib
import hmac
import json
import os
import re
import sys
import time

import common
from common import METHOD, URL

SKU = re.compile(r"[a-z0-9-]{1,32}")

# Headers that decide something. Two of one kind would let two programs read
# one request in two ways.
SINGLE = ("host", "content-type", "content-length", "x-timestamp", "x-signature")


class Refused(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status


def sign(key, timestamp, method, url, body):
    """What a client puts into X-Signature. client.py uses it too."""
    text = f"{timestamp}\n{method}\n{url}\n".encode() + body
    return hmac.new(key, text, hashlib.sha256).hexdigest()


def no_doubles(pairs):
    members = dict(pairs)
    if len(members) != len(pairs):
        raise ValueError("a member is given twice")
    return members


def no_constant(name):
    raise ValueError(f"{name} is not JSON")


def check(method, url, headers, body, product, key, limits, now):
    """Raises Refused unless the request is a signed cart that can be priced.
    `product` finds a sku in the catalog. The cheap checks come first, and
    the body is not parsed before the signature is known to be right."""
    if any(c in url for c in "%\\") or "//" in url or ".." in url:
        raise Refused(400, "suspicious path")
    if url != "/quote":
        raise Refused(404, "there is only /quote")
    if method != "POST":
        raise Refused(405, "use POST")

    values = {}
    for name, value in headers:
        name = name.lower()
        if name in SINGLE and name in values:
            raise Refused(400, f"two {name} headers")
        values[name] = value
    if "host" not in values:
        raise Refused(400, "no host header")
    kind = values.get("content-type", "").partition(";")[0].strip().lower()
    if kind != "application/json":
        raise Refused(415, "the content type is not application/json")

    timestamp = values.get("x-timestamp", "")
    if not re.fullmatch(r"[0-9]{1,12}", timestamp):
        raise Refused(401, "no valid x-timestamp")
    expected = sign(key, timestamp, method, url, body)
    given = values.get("x-signature", "")
    if not hmac.compare_digest(expected.encode(), given.encode()):
        raise Refused(401, "the signature is wrong")
    if abs(now - int(timestamp)) > limits["max_age"]:
        raise Refused(401, "the request is too old, or from the future")

    try:
        cart = json.loads(body, object_pairs_hook=no_doubles,
                          parse_constant=no_constant)
    except (ValueError, RecursionError):
        raise Refused(400, "the body is not valid JSON") from None
    check_cart(cart, product, limits)


def check_cart(cart, product, limits):
    if not isinstance(cart, dict) or set(cart) != {"items"}:
        raise Refused(422, "the body must be an object with `items` only")
    items = cart["items"]
    if not isinstance(items, list) or not items:
        raise Refused(422, "`items` must be a list, and not empty")
    if len(items) > limits["max_items"]:
        raise Refused(422, f"more than {limits['max_items']} items")
    seen = set()
    grams = 0
    for item in items:
        # A price in the cart is refused here: only the catalog has prices.
        if not isinstance(item, dict) or set(item) != {"sku", "qty"}:
            raise Refused(422, "an item must have `sku` and `qty` only")
        sku, qty = item["sku"], item["qty"]
        if not isinstance(sku, str) or not SKU.fullmatch(sku):
            raise Refused(422, "a sku is not valid")
        if sku in seen:
            raise Refused(422, f"{sku} is listed twice")
        seen.add(sku)
        # type() and not isinstance(): true is an int to Python.
        if type(qty) is not int or not 1 <= qty <= limits["max_qty"]:
            raise Refused(422, f"the qty of {sku} is not from 1 to {limits['max_qty']}")
        found = product(sku)
        if found is None:
            raise Refused(422, f"there is no {sku}")
        grams += found["grams"] * qty
    if grams > limits["max_grams"]:
        raise Refused(422, f"heavier than {limits['max_grams']} g")


def catalog_reader(catalog):
    """Looks a sku up in the catalog map, which can change at any time."""
    def product(sku):
        item = catalog.get(sku)
        return None if item is None else json.loads(item.value[0])
    return product


def main():
    from pyshr import SharedMap, SharedQueue, SQMode
    queue_name, map_name, catalog_name = sys.argv[1:]
    key = os.environ.get("WEBQUOTE_KEY", "").encode()
    if len(key) < 16:
        sys.exit("WEBQUOTE_KEY must have at least 16 characters")
    queue = SharedQueue(queue_name, SQMode.READ_ONLY)
    requests = SharedMap(map_name)
    product = catalog_reader(SharedMap(catalog_name, read_only=True))
    channel = common.Channel({
        "output": common.open_output,
        "response": common.open_output,
        "max_items": common.whole(1, 1000),
        "max_qty": common.whole(1, 1_000_000),
        "max_grams": common.whole(1, 200_000),
        "max_age": common.whole(1, 86400),
    })
    settings = channel.settings
    counts = {"valid": 0, "refused": 0}

    def handle(token):
        item = requests.get(token)
        if item is None:
            return                      # the web process gave it up
        entry = item.value
        try:
            check(entry[METHOD], entry[URL], common.headers_of(entry),
                  common.body_of(entry), product, key, settings, time.time())
        except Refused as e:
            counts["refused"] += 1
            if common.finish(requests, token, item, "refused", e.status,
                             common.error(str(e))):
                common.send_token(settings["response"], token)
            return
        except Exception as e:          # a broken catalog entry, or a bug
            print(f"{token}: {e!r}", file=sys.stderr, flush=True)
            if common.finish(requests, token, item, "failed", 500,
                             common.error("internal error")):
                common.send_token(settings["response"], token)
            return
        counts["valid"] += 1
        if common.finish(requests, token, item, "valid", 0):
            common.send_token(settings["output"], token)

    common.work(channel, queue, handle, lambda: channel.report(
        f"{counts['valid']} valid, {counts['refused']} refused", **counts))


if __name__ == "__main__":
    main()
