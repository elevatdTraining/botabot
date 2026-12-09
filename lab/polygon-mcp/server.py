"""A small MCP server exposing a few read-only Polygon.io market-data tools over Streamable HTTP.

It holds POLYGON_API_KEY (from its pod env) and adds it as an Authorization header on each call to
api.polygon.io; nothing in a sandbox ever sees the key. The request/response logic lives in
polygon.py (unit-tested). Five tools are defined; the gateway allow-lists four of them
(polygon_market_status is left out there, to prove the gateway refuses a tool the server offers).
"""

import os

import httpx
from mcp.server.mcpserver import MCPServer
from mcp.server.transport_security import TransportSecuritySettings

from polygon import auth_header, build_request, shape_response

KEY = os.environ.get("POLYGON_API_KEY", "")
BASE = os.environ.get("POLYGON_BASE_URL", "https://api.polygon.io")

mcp = MCPServer("polygon")


def _call(tool, args):
    method, url, params = build_request(tool, args, BASE)
    headers = auth_header(KEY)
    try:
        r = httpx.request(method, url, params=params, headers=headers, timeout=15)
    except httpx.HTTPError as e:
        return {"error": f"could not reach polygon: {e}"}
    try:
        body = r.json()
    except ValueError:
        body = {"error": r.text[:200]}
    return shape_response(tool, r.status_code, body)


@mcp.tool()
def polygon_daily_bars(ticker: str, from_date: str, to_date: str) -> dict:
    """Daily open/high/low/close/volume bars for a US stock over a date range (dates as YYYY-MM-DD). Data is delayed / end-of-day."""
    return _call("polygon_daily_bars", {"ticker": ticker, "from": from_date, "to": to_date})


@mcp.tool()
def polygon_previous_close(ticker: str) -> dict:
    """The previous trading day's open/high/low/close and volume for a US stock."""
    return _call("polygon_previous_close", {"ticker": ticker})


@mcp.tool()
def polygon_ticker_details(ticker: str) -> dict:
    """Reference details for a US stock ticker: company name, exchange, description, employees."""
    return _call("polygon_ticker_details", {"ticker": ticker})


@mcp.tool()
def polygon_ticker_news(ticker: str, limit: int = 5) -> dict:
    """Recent news articles about a US stock ticker (default 5)."""
    return _call("polygon_ticker_news", {"ticker": ticker, "limit": limit})


@mcp.tool()
def polygon_market_status() -> dict:
    """Whether US stock markets are currently open."""
    return _call("polygon_market_status", {})


if __name__ == "__main__":
    # In-cluster the only caller is the tools gateway; the gateway + Substrate egress are the real
    # controls, so the Host/Origin rebind checks only get in the way here.
    sec = TransportSecuritySettings(enable_dns_rebinding_protection=False, allowed_hosts=["*"], allowed_origins=["*"])
    mcp.run(transport="streamable-http", host="0.0.0.0", port=8080, transport_security=sec)
