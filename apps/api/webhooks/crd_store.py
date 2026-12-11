"""Storage abstraction for WebhookSubscription CRDs and HMAC secrets."""

from __future__ import annotations

import asyncio
import base64
import os
import secrets
from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any
from urllib.parse import urlparse
from uuid import UUID, uuid4

from .contract import EVENT_NAMES

VALID_EVENT_NAMES: frozenset[str] = frozenset(EVENT_NAMES.values())
CRD_GROUP = "nest.penguintech.io"
CRD_VERSION = "v1"
CRD_PLURAL = "webhooksubscriptions"


def validate_subscription_url(url: str) -> str:
    """Validate webhook target URL syntax and scheme."""
    if not isinstance(url, str) or not url.strip():
        raise ValueError("url must be a non-empty string")
    parsed = urlparse(url.strip())
    allow_http = os.environ.get("ALLOW_INSECURE_WEBHOOKS", "").lower() == "true"
    allowed_schemes = {"https", "http"} if allow_http else {"https"}
    if parsed.scheme not in allowed_schemes:
        raise ValueError("url must use https")
    if not parsed.netloc or parsed.username or parsed.password:
        raise ValueError("url must have a valid host without userinfo")
    return url.strip()


def validate_subscription_events(events: list[str]) -> list[str]:
    """Validate and deduplicate subscribed WH-01 event names."""
    if not isinstance(events, list) or not events:
        raise ValueError("events must be a non-empty list")
    seen: list[str] = []
    for item in events:
        if not isinstance(item, str) or item not in VALID_EVENT_NAMES:
            raise ValueError(f"unsupported webhook event: {item!r}")
        if item not in seen:
            seen.append(item)
    return seen


@dataclass(slots=True)
class WebhookSubscriptionRecord:
    """Internal representation of a tenant's WebhookSubscription."""

    public_id: str
    cr_name: str
    namespace: str
    tenant_id: str
    url: str
    events: list[str]
    secret_ref: str
    enabled: bool = True
    state: str = "active"
    failure_count: int = 0
    last_delivered_at: str | None = None
    last_error: str | None = None
    created_at: str = field(
        default_factory=lambda: datetime.now(timezone.utc).strftime(
            "%Y-%m-%dT%H:%M:%SZ"
        )
    )

    def to_dto(self) -> dict[str, Any]:
        """Serialize to explicit public DTO (never includes signing key)."""
        return {
            "id": self.public_id,
            "tenantId": self.tenant_id,
            "url": self.url,
            "events": list(self.events),
            "enabled": self.enabled,
            "state": self.state,
            "failureCount": self.failure_count,
            "lastDeliveredAt": self.last_delivered_at,
            "lastError": self.last_error,
            "createdAt": self.created_at,
        }


class WebhookStore(ABC):
    """Persistence interface for WebhookSubscription CRs + HMAC Secrets."""

    @abstractmethod
    async def list_subscriptions(
        self, tenant_id: str
    ) -> list[WebhookSubscriptionRecord]:
        """List all webhook subscriptions for a tenant."""

    @abstractmethod
    async def get_subscription(
        self, tenant_id: str, public_id: str
    ) -> WebhookSubscriptionRecord | None:
        """Fetch a single webhook subscription by public_id within tenant."""

    @abstractmethod
    async def create_subscription(
        self,
        tenant_id: str,
        url: str,
        events: list[str],
        enabled: bool = True,
    ) -> tuple[WebhookSubscriptionRecord, str]:
        """Create a subscription and return (record, hex_signing_secret)."""

    @abstractmethod
    async def update_subscription(
        self,
        tenant_id: str,
        public_id: str,
        *,
        url: str | None = None,
        events: list[str] | None = None,
        enabled: bool | None = None,
    ) -> WebhookSubscriptionRecord | None:
        """Patch an existing subscription."""

    @abstractmethod
    async def delete_subscription(self, tenant_id: str, public_id: str) -> bool:
        """Delete a subscription and its associated secret."""


class MemoryWebhookStore(WebhookStore):
    """In-memory WebhookStore for unit/integration tests."""

    def __init__(self) -> None:
        self._records: dict[tuple[str, str], WebhookSubscriptionRecord] = {}
        self._secrets: dict[str, bytes] = {}
        self._lock = asyncio.Lock()

    async def list_subscriptions(
        self, tenant_id: str
    ) -> list[WebhookSubscriptionRecord]:
        async with self._lock:
            return [r for (t, _), r in self._records.items() if t == tenant_id]

    async def get_subscription(
        self, tenant_id: str, public_id: str
    ) -> WebhookSubscriptionRecord | None:
        async with self._lock:
            return self._records.get((tenant_id, public_id))

    async def create_subscription(
        self,
        tenant_id: str,
        url: str,
        events: list[str],
        enabled: bool = True,
    ) -> tuple[WebhookSubscriptionRecord, str]:
        public_id = str(uuid4())
        cr_name = f"wsub-{public_id[:12]}"
        secret_name = f"wsub-secret-{public_id[:12]}"
        raw_key = secrets.token_bytes(32)

        rec = WebhookSubscriptionRecord(
            public_id=public_id,
            cr_name=cr_name,
            namespace="nest",
            tenant_id=tenant_id,
            url=url,
            events=list(events),
            secret_ref=secret_name,
            enabled=enabled,
        )
        async with self._lock:
            self._records[(tenant_id, public_id)] = rec
            self._secrets[secret_name] = raw_key
        return rec, raw_key.hex()

    async def update_subscription(
        self,
        tenant_id: str,
        public_id: str,
        *,
        url: str | None = None,
        events: list[str] | None = None,
        enabled: bool | None = None,
    ) -> WebhookSubscriptionRecord | None:
        async with self._lock:
            rec = self._records.get((tenant_id, public_id))
            if rec is None:
                return None
            if url is not None:
                rec.url = url
            if events is not None:
                rec.events = list(events)
            if enabled is not None:
                rec.enabled = enabled
                if enabled and rec.state == "suspended":
                    rec.state = "active"
                    rec.failure_count = 0
            return rec

    async def delete_subscription(self, tenant_id: str, public_id: str) -> bool:
        async with self._lock:
            rec = self._records.pop((tenant_id, public_id), None)
            if rec is None:
                return False
            self._secrets.pop(rec.secret_ref, None)
            return True


class K8sWebhookStore(WebhookStore):
    """Kubernetes CRD + Secret-backed WebhookStore."""

    def __init__(self, namespace: str = "nest") -> None:
        from kubernetes import client, config

        try:
            config.load_incluster_config()
        except config.ConfigException:
            config.load_kube_config()

        self._namespace = namespace
        self._custom = client.CustomObjectsApi()
        self._core = client.CoreV1Api()

    @staticmethod
    def _from_cr(obj: dict[str, Any]) -> WebhookSubscriptionRecord:
        meta = obj.get("metadata", {})
        spec = obj.get("spec", {})
        status = obj.get("status", {})
        return WebhookSubscriptionRecord(
            public_id=spec.get("publicId") or meta.get("name", ""),
            cr_name=meta.get("name", ""),
            namespace=meta.get("namespace", "nest"),
            tenant_id=spec.get("tenant", ""),
            url=spec.get("url", ""),
            events=list(spec.get("events", [])),
            secret_ref=spec.get("secretRef", ""),
            enabled=spec.get("enabled", True),
            state=status.get("state", "active"),
            failure_count=int(status.get("failureCount", 0)),
            last_delivered_at=status.get("lastDeliveredAt"),
            last_error=status.get("lastError"),
            created_at=meta.get("creationTimestamp", ""),
        )

    async def list_subscriptions(
        self, tenant_id: str
    ) -> list[WebhookSubscriptionRecord]:
        resp = await asyncio.to_thread(
            self._custom.list_namespaced_custom_object,
            CRD_GROUP,
            CRD_VERSION,
            self._namespace,
            CRD_PLURAL,
        )
        items = resp.get("items", [])
        return [
            self._from_cr(item)
            for item in items
            if item.get("spec", {}).get("tenant") == tenant_id
        ]

    async def get_subscription(
        self, tenant_id: str, public_id: str
    ) -> WebhookSubscriptionRecord | None:
        subs = await self.list_subscriptions(tenant_id)
        for sub in subs:
            if sub.public_id == public_id:
                return sub
        return None

    async def create_subscription(
        self,
        tenant_id: str,
        url: str,
        events: list[str],
        enabled: bool = True,
    ) -> tuple[WebhookSubscriptionRecord, str]:
        UUID(tenant_id)
        public_id = str(uuid4())
        cr_name = f"wsub-{public_id[:12]}"
        secret_name = f"wsub-secret-{public_id[:12]}"
        raw_key = secrets.token_bytes(32)

        secret_body = {
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": secret_name, "namespace": self._namespace},
            "type": "Opaque",
            "data": {"signing-key": base64.b64encode(raw_key).decode("ascii")},
        }
        await asyncio.to_thread(
            self._core.create_namespaced_secret, self._namespace, secret_body
        )

        cr_body = {
            "apiVersion": f"{CRD_GROUP}/{CRD_VERSION}",
            "kind": "WebhookSubscription",
            "metadata": {"name": cr_name, "namespace": self._namespace},
            "spec": {
                "publicId": public_id,
                "url": url,
                "tenant": tenant_id,
                "events": events,
                "secretRef": secret_name,
                "enabled": enabled,
            },
        }
        created = await asyncio.to_thread(
            self._custom.create_namespaced_custom_object,
            CRD_GROUP,
            CRD_VERSION,
            self._namespace,
            CRD_PLURAL,
            cr_body,
        )
        return self._from_cr(created), raw_key.hex()

    async def update_subscription(
        self,
        tenant_id: str,
        public_id: str,
        *,
        url: str | None = None,
        events: list[str] | None = None,
        enabled: bool | None = None,
    ) -> WebhookSubscriptionRecord | None:
        existing = await self.get_subscription(tenant_id, public_id)
        if existing is None:
            return None
        spec_patch: dict[str, Any] = {}
        if url is not None:
            spec_patch["url"] = url
        if events is not None:
            spec_patch["events"] = events
        if enabled is not None:
            spec_patch["enabled"] = enabled

        patched = await asyncio.to_thread(
            self._custom.patch_namespaced_custom_object,
            CRD_GROUP,
            CRD_VERSION,
            self._namespace,
            CRD_PLURAL,
            existing.cr_name,
            {"spec": spec_patch},
        )
        return self._from_cr(patched)

    async def delete_subscription(self, tenant_id: str, public_id: str) -> bool:
        existing = await self.get_subscription(tenant_id, public_id)
        if existing is None:
            return False
        await asyncio.to_thread(
            self._custom.delete_namespaced_custom_object,
            CRD_GROUP,
            CRD_VERSION,
            self._namespace,
            CRD_PLURAL,
            existing.cr_name,
        )
        if existing.secret_ref:
            try:
                await asyncio.to_thread(
                    self._core.delete_namespaced_secret,
                    existing.secret_ref,
                    self._namespace,
                )
            except Exception:  # noqa: BLE001
                pass
        return True
