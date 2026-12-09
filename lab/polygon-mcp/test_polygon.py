from polygon import auth_header, build_request, shape_response

BASE = "https://api.polygon.io"


def test_auth_header_strips_key():
    # The key read from a Secret file keeps its trailing newline; an unstripped Bearer value is an
    # illegal header and every call fails.
    assert auth_header("abc123\n") == {"Authorization": "Bearer abc123"}
    assert auth_header("  k ") == {"Authorization": "Bearer k"}


def test_daily_bars_url():
    method, url, params = build_request(
        "polygon_daily_bars",
        {"ticker": "AAPL", "from": "2026-06-01", "to": "2026-06-30"},
        BASE,
    )
    assert method == "GET"
    assert url == f"{BASE}/v2/aggs/ticker/AAPL/range/1/day/2026-06-01/2026-06-30"
    # The API key is an auth header the server adds, never in the url or query.
    assert "apiKey" not in params and "apikey" not in {k.lower() for k in params}


def test_daily_bars_shape():
    got = shape_response(
        "polygon_daily_bars",
        200,
        {"status": "OK", "results": [{"t": 0, "o": 1, "h": 2, "l": 0.5, "c": 1.5, "v": 100}]},
    )
    assert got == {"bars": [{"date": "1970-01-01", "open": 1, "high": 2, "low": 0.5, "close": 1.5, "volume": 100}]}


def test_previous_close_shape():
    got = shape_response(
        "polygon_previous_close",
        200,
        {"ticker": "AAPL", "status": "OK", "results": [{"T": "AAPL", "t": 0, "o": 10, "h": 13, "l": 9, "c": 12, "v": 1000}]},
    )
    assert got == {"ticker": "AAPL", "date": "1970-01-01", "open": 10, "high": 13, "low": 9, "close": 12, "volume": 1000}


def test_ticker_details_shape():
    got = shape_response(
        "polygon_ticker_details",
        200,
        {"status": "OK", "results": {
            "ticker": "AAPL", "name": "Apple Inc.", "market": "stocks",
            "primary_exchange": "XNAS", "currency_name": "usd",
            "description": "Maker of iPhones.", "homepage_url": "https://apple.com",
            "total_employees": 161000}},
    )
    assert got == {
        "ticker": "AAPL", "name": "Apple Inc.", "market": "stocks", "exchange": "XNAS",
        "currency": "usd", "description": "Maker of iPhones.",
        "homepage": "https://apple.com", "employees": 161000,
    }


def test_ticker_news_url_and_shape():
    method, url, params = build_request("polygon_ticker_news", {"ticker": "AAPL", "limit": 3}, BASE)
    assert url == f"{BASE}/v2/reference/news"
    assert params.get("ticker") == "AAPL" and str(params.get("limit")) == "3"
    got = shape_response(
        "polygon_ticker_news",
        200,
        {"status": "OK", "results": [
            {"title": "Apple up", "article_url": "https://n/1", "published_utc": "2026-12-01T00:00:00Z", "publisher": {"name": "Wire"}}]},
    )
    assert got == {"news": [{"title": "Apple up", "url": "https://n/1", "published": "2026-12-01T00:00:00Z", "publisher": "Wire"}]}


def test_previous_close_empty_results_is_readable_error():
    # Polygon returns HTTP 200 with no results for an unknown/typo'd ticker — must not crash.
    got = shape_response("polygon_previous_close", 200, {"ticker": "APPL", "status": "OK", "resultsCount": 0, "results": []})
    assert "error" in got and "APPL" in got["error"]
    assert "date" not in got


def test_previous_close_missing_results_key_is_readable_error():
    got = shape_response("polygon_previous_close", 200, {"ticker": "X", "status": "OK"})
    assert "error" in got


def test_daily_bars_empty_results_is_empty_not_crash():
    got = shape_response("polygon_daily_bars", 200, {"status": "OK", "results": []})
    assert got == {"bars": []}


def test_daily_bars_row_missing_keys_does_not_crash():
    got = shape_response("polygon_daily_bars", 200, {"status": "OK", "results": [{"t": 0}]})
    assert got["bars"][0]["date"] == "1970-01-01"
    assert got["bars"][0]["close"] is None


def test_error_is_surfaced():
    got = shape_response("polygon_daily_bars", 429, {"status": "ERROR", "error": "exceeded the request limit"})
    assert "error" in got
    assert "429" in got["error"] and "exceeded the request limit" in got["error"]
    assert "bars" not in got
