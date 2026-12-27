#!/usr/bin/env python3
"""The third program: prices a cart that the validator has let through.

    pricer.py <valid queue> <request map> <catalog map>

Writes the quote and its status into the request's map entry, and hands the
token to the web process (setting `output`)."""

import json
import sys
from decimal import ROUND_HALF_UP, Decimal, InvalidOperation

import common
from validator import catalog_reader

# Name, grams it can hold, price in cents.
CARTONS = (("small", 2_000, 450), ("medium", 10_000, 900), ("large", 25_000, 1_600))


def cartons_for(grams):
    """The cheapest cartons that hold this weight.

    cost[g] is the cheapest way to ship g grams: the best over the last
    carton added. This is most of the work of a quote, a few milliseconds
    for a heavy cart, and why the config starts more pricers than
    validators."""
    cost = [0] * (grams + 1)
    last = [None] * (grams + 1)
    small, medium, large = CARTONS
    (_, s, sc), (_, m, mc), (_, l, lc) = CARTONS
    for g in range(1, grams + 1):
        best = cost[g - s if g > s else 0] + sc
        pick = small
        c = cost[g - m if g > m else 0] + mc
        if c < best:
            best, pick = c, medium
        c = cost[g - l if g > l else 0] + lc
        if c < best:
            best, pick = c, large
        cost[g] = best
        last[g] = pick
    used = {}
    g = grams
    while g > 0:
        name, holds, _ = last[g]
        used[name] = used.get(name, 0) + 1
        g -= holds
    return cost[grams], used


def money(cents):
    return f"{cents // 100}.{cents % 100:02}"


def share(cents, rate):
    return int((cents * rate).quantize(Decimal(1), ROUND_HALF_UP))


def price(cart, product, tax_rate, discount_from, discount_rate):
    """The quote for a valid cart. All amounts are whole cents until they
    are printed. KeyError if a product has left the catalog."""
    lines = []
    subtotal = grams = 0
    for item in cart["items"]:
        found = product(item["sku"])
        if found is None:
            raise KeyError(item["sku"])
        amount = found["cents"] * item["qty"]
        subtotal += amount
        grams += found["grams"] * item["qty"]
        lines.append({"sku": item["sku"], "name": found["name"], "qty": item["qty"],
                      "each": money(found["cents"]), "amount": money(amount)})
    discount = share(subtotal, discount_rate) if subtotal >= discount_from else 0
    shipping, cartons = cartons_for(grams)
    tax = share(subtotal - discount + shipping, tax_rate)
    return {"lines": lines, "subtotal": money(subtotal), "discount": money(discount),
            "shipping": money(shipping), "cartons": cartons, "tax": money(tax),
            "total": money(subtotal - discount + shipping + tax)}


def rate(text):
    try:
        r = Decimal(text)
        if 0 <= r <= 1:
            return r
    except InvalidOperation:            # no number, or a NaN compared
        pass
    raise ValueError("not a number from 0 to 1")


def main():
    from pyshr import SharedMap, SharedQueue, SQMode
    queue_name, map_name, catalog_name = sys.argv[1:]
    queue = SharedQueue(queue_name, SQMode.READ_ONLY)
    requests = SharedMap(map_name)
    product = catalog_reader(SharedMap(catalog_name, read_only=True))
    channel = common.Channel({
        "output": common.open_output,
        "tax_rate": rate,
        "discount_from": common.whole(0, 10**9),
        "discount_rate": rate,
    })
    settings = channel.settings
    counts = {"priced": 0, "failed": 0}

    def handle(token):
        item = requests.get(token)
        if item is None:
            return                      # the web process gave it up
        try:
            quote = price(json.loads(common.body_of(item.value)), product,
                          settings["tax_rate"], settings["discount_from"],
                          settings["discount_rate"])
            counts["priced"] += 1
            state, status, output = "priced", 200, json.dumps(quote).encode()
        except Exception as e:
            counts["failed"] += 1
            print(f"{token}: {e!r}", file=sys.stderr, flush=True)
            state, status, output = "failed", 500, common.error("internal error")
        if common.finish(requests, token, item, state, status, output):
            common.send_token(settings["output"], token)

    common.work(channel, queue, handle, lambda: channel.report(
        f"{counts['priced']} priced", **counts))


if __name__ == "__main__":
    main()
