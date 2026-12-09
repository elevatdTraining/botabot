"""Pure request/response logic for the Polygon tools — no network, so it's unit-testable.

`build_request` maps a tool call to a Polygon REST request (the API key is never here; the
server adds it as an Authorization header). `shape_response` trims Polygon's payload to a compact
shape, and turns any non-200 into a readable error instead of raising or returning empty data.
"""

from datetime import datetime, timezone


def _date(ms):
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).strftime("%Y-%m-%d")


def auth_header(key):
    """The Authorization header for Polygon. Strips the key, since one read from a Secret file
    keeps a trailing newline that makes the header value illegal."""
    return {"Authorization": f"Bearer {key.strip()}"}


def build_request(tool, args, base_url):
    t = args.get("ticker", "")
    if tool == "polygon_daily_bars":
        url = f"{base_url}/v2/aggs/ticker/{t}/range/1/day/{args['from']}/{args['to']}"
        return "GET", url, {"adjusted": "true", "sort": "asc"}
    if tool == "polygon_previous_close":
        return "GET", f"{base_url}/v2/aggs/ticker/{t}/prev", {"adjusted": "true"}
    if tool == "polygon_ticker_details":
        return "GET", f"{base_url}/v3/reference/tickers/{t}", {}
    if tool == "polygon_ticker_news":
        return "GET", f"{base_url}/v2/reference/news", {"ticker": t, "limit": args.get("limit", 5)}
    if tool == "polygon_market_status":
        return "GET", f"{base_url}/v1/marketstatus/now", {}
    raise ValueError(f"unknown tool: {tool}")


def shape_response(tool, status, body):
    if status != 200:
        msg = body.get("error") or body.get("message") or body.get("status") or "unknown error"
        return {"error": f"polygon returned {status}: {msg}"}

    if tool == "polygon_daily_bars":
        bars = [
            {"date": _date(r["t"]), "open": r["o"], "high": r["h"], "low": r["l"], "close": r["c"], "volume": r["v"]}
            for r in body.get("results", [])
        ]
        return {"bars": bars}

    if tool == "polygon_previous_close":
        r = (body.get("results") or [{}])[0]
        return {
            "ticker": body.get("ticker") or r.get("T"),
            "date": _date(r["t"]),
            "open": r.get("o"), "high": r.get("h"), "low": r.get("l"), "close": r.get("c"), "volume": r.get("v"),
        }

    if tool == "polygon_ticker_details":
        r = body.get("results", {})
        return {
            "ticker": r.get("ticker"), "name": r.get("name"), "market": r.get("market"),
            "exchange": r.get("primary_exchange"), "currency": r.get("currency_name"),
            "description": r.get("description"), "homepage": r.get("homepage_url"),
            "employees": r.get("total_employees"),
        }

    if tool == "polygon_ticker_news":
        news = [
            {"title": n.get("title"), "url": n.get("article_url"), "published": n.get("published_utc"),
             "publisher": (n.get("publisher") or {}).get("name")}
            for n in body.get("results", [])
        ]
        return {"news": news}

    if tool == "polygon_market_status":
        return {"market": body.get("market"), "server_time": body.get("serverTime")}

    raise ValueError(f"unknown tool: {tool}")
