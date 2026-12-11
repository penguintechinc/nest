# Outbound webhook contract (WH-01)

This is a Python 3.13 stdlib library in `apps/api/webhooks`, portable to the
planned hub API. It provides validated immutable events, subscription matching,
and HMAC authentication. Importing it installs no routes, workers or persistence.
Outbound delivery is **not available yet**. The existing Kubernetes admission
webhooks and `WebhookSubscription` CRD are separate mechanisms and do not invoke
this library.

## Identity and authorization boundary

The integration must authenticate the caller, derive `tenant_id` from validated
identity claims, verify scopes, and verify resource/container ownership **before**
constructing an event or subscription. DTO validation and matching do not grant
authorization. A caller-supplied tenant UUID must never establish ownership.

All identifiers are canonical lowercase, non-nil public UUIDs. Database surrogate
integers, resource names, usernames, email addresses, SQL, object keys, content and
arbitrary metadata are excluded. There is no free-form `details` field. Object
events require an object UUID and its containing bucket UUID (`container_id`).
Native object identity requires a future persistent UUID registry; do not derive
identity from a mutable object key, and do not invent identities in event adapters.

## Stable catalog

`EventType` and `ResourceKind` are `IntEnum` values. Numeric codes are permanent;
names are public protocol strings. JSON includes both `event_type` and
`event_name`; they must agree exactly. Resource kinds are USER=1, DATABASE=2,
BUCKET=3, OBJECT=4. Other event/resource combinations are rejected.

| Code | Public name               | Resource kind |
| ---- | ------------------------- | ------------- |
| 101  | `user.created`            | 1             |
| 102  | `user.updated`            | 1             |
| 103  | `user.deleted`            | 1             |
| 104  | `user.read`               | 1             |
| 201  | `database.created`        | 2             |
| 202  | `database.updated`        | 2             |
| 203  | `database.deleted`        | 2             |
| 204  | `database.read`           | 2             |
| 301  | `bucket.created`          | 3             |
| 302  | `bucket.updated`          | 3             |
| 303  | `bucket.deleted`          | 3             |
| 304  | `bucket.read`             | 3             |
| 401  | `object.created`          | 4             |
| 402  | `object.deleted`          | 4             |
| 403  | `object.read`             | 4             |
| 404  | `object.metadata_updated` | 4             |

These events describe authoritative completed operations, not requests accepted
for asynchronous processing. A future adapter must emit `database.created` only
after successful provisioning, and `database.deleted` only after successful
deletion; the same success requirement applies to other operations. Additional
requested/failed lifecycle event codes are not in v1; request acceptance cannot
be substituted for completion.
Read events describe authorized successful reads, never attempted access. There
is no generic object update/overwrite/content-write event. Do not claim an
`object.created` event for an overwrite without a separately approved contract.

## Schema and exact bytes

`WebhookEvent` is a frozen slotted dataclass. Construct it with UUID objects,
concrete enum members, and an aware zero-offset UTC `datetime`; strings, raw
integer enum substitutes and booleans are rejected by the constructor.
`to_bytes()` produces compact UTF-8 JSON, lexically sorted keys, no newline,
explicit null optional UUIDs and six-digit microsecond UTC timestamps:

```json
{
  "actor_id": null,
  "container_id": null,
  "correlation_id": null,
  "event_id": "11111111-1111-4111-8111-111111111111",
  "event_name": "user.created",
  "event_type": 101,
  "occurred_at": "2026-11-06T12:00:00.000000Z",
  "resource_id": "33333333-3333-4333-8333-333333333333",
  "resource_kind": 1,
  "schema_version": 1,
  "tenant_id": "22222222-2222-4222-8222-222222222222"
}
```

Every displayed field is required on input. `actor_id`, `correlation_id`, and
`container_id` alone may be null; objects require non-null `container_id`, and
other resource kinds require null. `schema_version` must be integer 1. Wire enum
codes must be JSON integers. Event, tenant and resource UUIDs cannot be null.
`occurred_at` is event occurrence time, separate from delivery/signature time.

`from_bytes()` rejects non-bytes input, invalid UTF-8, bodies outside 1–4096 bytes,
duplicate keys, NaN/Infinity, unknown/missing fields, malformed/nil/noncanonical
UUIDs, noncanonical UTC timestamps, mismatched names/codes and unsupported versions.
It accepts insignificant JSON whitespace/key order, but signatures authenticate
the original exact bytes. All validation failures raise `ValueError`.

## Subscription matching

`SubscriptionFilter(tenant_id, events=DEFAULT_EVENTS, resource_ids=None,
container_ids=None)` snapshots input sets into immutable frozensets. The default
catalog contains only non-read events. Reads require explicit concrete enum
selection; there are no wildcard strings or wildcard event codes. An explicit
empty event set is invalid. Match conditions are conjunctive:

1. Exact tenant UUID equality (including for explicit read subscriptions).
2. Event membership in the selected set.
3. Resource UUID membership when `resource_ids` is supplied.
4. Container UUID membership when `container_ids` is supplied.

Each optional UUID filter has at most 256 entries. `None` leaves that dimension
unrestricted; an explicit empty set matches nothing. A container filter excludes
events without containers. Input collections must be sets/frozensets, not arbitrary
iterators, and every member must be a concrete valid UUID or event enum as
appropriate. These filters store no resource records, content, or endpoint URL.

## Signature protocol v1

The future HTTP adapter uses `Nest-Webhook-Signature` with exactly one value:

```text
v1,t=<unsigned decimal Unix seconds>,id=<canonical event UUID>,h=<64 lowercase hex digits>
```

There is no whitespace, trailing newline, extra component, leading timestamp zero
(except `0`), duplicate component, or alternate version. Times are integers from
0 through 2^63−1. The header is at most 160 characters.

```text
message = ASCII(timestamp) || "." || ASCII(event_id) || "." || exact_body_bytes
h = lowercase_hex(HMAC-SHA256(key, message))
```

`sign(body, timestamp=..., key=...)` first parses the bounded validated body and
derives the header ID from its event ID. Key material must be immutable bytes,
32–4096 bytes long, generated securely by the future runtime and stored in an
approved secret manager. The library does not generate, persist, or log keys.

For the exact JSON bytes above, public test key `bytes(range(32))`, and timestamp
`1793966400`, the complete header is:

```text
v1,t=1793966400,id=11111111-1111-4111-8111-111111111111,h=7de7cf4ab18b713a7c9c75f36722a726f42d26f3cf8ec431c6198b04febd1019
```

Receiver example using the same implementation (keys come from secret storage):

```python
from apps.api.webhooks import SignatureVerifier

verifier = SignatureVerifier(
    keys=(current_key, previous_key),
    max_age_seconds=300,
    max_future_seconds=30,
)
event = verifier.verify(raw_request_body, signature_header, now=unix_seconds)
```

Transport integration must cap the request body at 4096 bytes while reading it,
reject missing or repeated signature headers, and pass the original bytes without
JSON reserialization. `verify()` independently bounds the body before JSON parsing.
It validates header syntax/version and the timestamp window, validates the payload,
requires the header event ID to equal the payload ID, then uses `compare_digest`
against each active key without an early success exit. It returns the validated
event or raises `ValueError`; it never returns unverified event data on failure.
Parsing is bounded but occurs before HMAC, so consumers must also bound request
rate and concurrent requests. Do not log bodies or keys on validation failure.

The allowed window is inclusive: `now - max_age_seconds <= timestamp <= now +
max_future_seconds`. Both policy values are integers from 0 through 3600; zero is
valid. Receiver clocks must be synchronized. The active keyring is an immutable
tuple of 1–4 distinct keys; rotation accepts either current or overlapping previous
keys, then removes retired keys. Header key IDs and multi-signature formats are
not defined in v1.

**Freshness is not duplicate prevention.** A valid request can be replayed inside
its time window. The future receiver must durably deduplicate `(tenant_id,
event_id)` for its retention period, after authenticating the signature and before
performing side effects. Retries preserve event ID/body and may use fresh attempt
timestamps; deduplication must not depend on the signature or its timestamp.

## Remaining runtime boundaries

WH-01 has no HTTP endpoints, subscription storage, license/feature-flag decisions,
event-source adapters, object identity registry, transactional outbox, dispatcher,
retry scheduling, delivery history, durable replay protection or destination
network policy. Future slices must implement and exercise those real paths before
advertising delivery. In particular, endpoint URL validation/SSRF defense, tenant
authorization, authoritative success hooks, encrypted key storage, PostHog gating,
licensing, OTel signals and operational controls belong to the runtime integration.
No fallback routes or simulated delivery are provided.

Local worktree coordination uses the canonical root files
`/home/penguin/code/nest/.PLAN` and `/home/penguin/code/nest/.TODO`.
An inherited worktree `.TODO` is historical context, not the active plan; do not
create a parallel copied plan in the worktree.

## Focused verification

```bash
PYTHONPATH=. python3 -m pytest -q tests/webhooks --cov=apps.api.webhooks --cov-branch --cov-report=term-missing --cov-fail-under=90
python3 -m mypy --strict --explicit-package-bases apps/api/webhooks tests/webhooks
ruff check apps/api/webhooks tests/webhooks
ruff format --check apps/api/webhooks tests/webhooks
```

These tests execute real serialization, HMAC, parsing, key rotation, matching,
tamper checks and replay-window boundaries. They do not mock cryptography or import
the old API application fixtures. Container validation remains a separate build
check; a local pure-library test run does not establish runtime delivery readiness.
