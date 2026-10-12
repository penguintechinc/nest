"""ASGI request-metrics layer: latency histogram, 401 auth-denial counting, span route naming.

Sits inside the OTel span layer and outside auth, so it sees every response — including 401s
the OIDC middleware writes before Quart ever runs. The route *template* is handed over by the
Quart ``after_request`` hook through ``scope["state"]`` (per-request, see ``RequestStateIsolation``).
"""

from __future__ import annotations

import time
from collections.abc import Awaitable, Callable
from typing import Any

from obs import metrics
from opentelemetry import trace

Scope = dict[str, Any]
Receive = Callable[[], Awaitable[dict[str, Any]]]
Send = Callable[[dict[str, Any]], Awaitable[None]]
ASGIApp = Callable[[Scope, Receive, Send], Awaitable[None]]

ROUTE_STATE_KEY = "nest.route"
UNMATCHED_ROUTE = "<unmatched>"
# Span attributes that would otherwise carry the raw path (tenant ids); overwritten with the template.
_ROUTE_ATTRS = ("http.route", "http.target", "http.url", "url.path", "url.full")


def _route(scope: Scope) -> str:
    """Route template stashed by the Quart after_request hook, else the unmatched constant."""
    state = scope.get("state") or {}
    return str(state.get(ROUTE_STATE_KEY, UNMATCHED_ROUTE))


class RequestMetricsMiddleware:
    """Record nest_hub_request_duration_seconds and count 401 responses as auth denials."""

    def __init__(self, app: ASGIApp) -> None:
        """Wrap ``app``."""
        self._app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        """Time the request; label by method, route template and status class."""
        if scope["type"] != "http":
            await self._app(scope, receive, send)
            return
        start = time.perf_counter()
        status = 500

        async def send_capture(message: dict[str, Any]) -> None:
            nonlocal status
            if message["type"] == "http.response.start":
                status = int(message["status"])
                # Must happen before the OTel layer sees the final body message and ends the span.
                span = trace.get_current_span()
                route = _route(scope)
                span.update_name(
                    f"{metrics.normalize_method(str(scope.get('method', '')))} {route}"
                )
                for key in _ROUTE_ATTRS:
                    span.set_attribute(key, route)
            await send(message)

        try:
            await self._app(scope, receive, send_capture)
        finally:
            route = _route(scope)
            try:
                method = metrics.normalize_method(str(scope.get("method", "")))
                metrics.record_request(
                    method,
                    route,
                    status,
                    time.perf_counter() - start,
                )
                if status == 401:
                    metrics.auth_denied("unauthenticated")
            except Exception:  # noqa: BLE001 - telemetry failure is never a request failure
                pass
