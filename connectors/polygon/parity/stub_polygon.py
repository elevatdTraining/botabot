"""A stdlib-only fake of api.polygon.io for the parity harness (port 9000).

Every request must carry `Authorization: Bearer parity-key`. Routes and bodies are fixed so the
Python and Rust servers can be diffed against the same upstream.
"""

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

PREV_AAPL = {"ticker": "AAPL", "status": "OK", "results": [
    {"T": "AAPL", "t": 1796688000000, "o": 350.63, "h": 354.7, "l": 348.16, "c": 354.05, "v": 38083153.0}]}
BARS = {"ticker": "AAPL", "status": "OK", "results": [
    {"t": 1796083200000, "o": 1, "h": 2, "l": 0.5, "c": 1.5, "v": 100}, {"t": 1796169600000}]}
DETAILS = {"status": "OK", "results": {
    "ticker": "AAPL", "name": "Apple Inc.", "market": "stocks", "primary_exchange": "XNAS",
    "currency_name": "usd", "description": "Café ünïcode", "homepage_url": "https://www.apple.com",
    "total_employees": 161000}}
BAD_QUERY = (400, {"error": "bad query"})


def news(limit):
    items = []
    for i in range(1, min(limit, 10) + 1):
        items.append({"title": f"Apple — up {i}", "article_url": f"https://n/{i}",
                      "published_utc": f"2026-12-0{i}T00:00:00Z",
                      "publisher": None if i == 2 else {"name": "Wire"}})
    return {"status": "OK", "results": items}


def route(path, q):
    if path == "/v2/aggs/ticker/AAPL/prev":
        return (200, PREV_AAPL) if q == {"adjusted": ["true"]} else BAD_QUERY
    if path == "/v2/aggs/ticker/APPL/prev":
        return 200, {"ticker": "APPL", "status": "OK", "resultsCount": 0, "results": []}
    if path == "/v2/aggs/ticker/RATE/prev":
        return 429, {"status": "ERROR", "error": "exceeded the request limit"}
    if path == "/v2/aggs/ticker/HTML/prev":
        return 502, "<html>bad gateway</html>"
    if path == "/v2/aggs/ticker/AAPL/range/1/day/2026-12-01/2026-12-05":
        return (200, BARS) if q == {"adjusted": ["true"], "sort": ["asc"]} else BAD_QUERY
    if path == "/v3/reference/tickers/AAPL":
        return 200, DETAILS
    if path == "/v2/reference/news":
        limit = q.get("limit", [""])
        if q.get("ticker") != ["AAPL"] or len(limit) != 1 or not limit[0].isdigit():
            return BAD_QUERY
        return 200, news(int(limit[0]))
    if path == "/v1/marketstatus/now":
        return 200, {"market": "closed", "serverTime": "2026-12-14T10:00:00-05:00"}
    return 404, {"status": "NOT_FOUND", "message": "no route"}


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        u = urlsplit(self.path)
        if self.headers.get("Authorization") != "Bearer parity-key":
            status, body = 401, {"status": "ERROR", "error": "bad key"}
        else:
            status, body = route(u.path, parse_qs(u.query, keep_blank_values=True))
        if isinstance(body, str):
            data, ctype = body.encode(), "text/html"
        else:
            data, ctype = json.dumps(body).encode(), "application/json"
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", 9000), Handler).serve_forever()
