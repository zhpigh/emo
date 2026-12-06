# ADR 0013: Mastodon uses the official REST API with bounded polling

- Status: Proposed
- Date: 2026-12-06

## Context

Mastodon integration must preserve emo's single resident daemon, outbound-only network model, references-only persistence, explicit send authorization, and no-auto-reply rule. Mastodon documents official OAuth-authenticated REST methods for notifications and status creation, plus optional user streaming.

The reviewed streaming documentation does not define replay, reconnect, or retention guarantees sufficient for emo to promise gap-free recovery. emo also has no message cursor or dedupe store by design. A public webhook, cloud relay, listener, scraper, or unofficial account protocol would violate the product invariants.

## Decision

Implement Mastodon as an independent `emo-channel-mastodon` adapter using only the owner-selected instance's official HTTPS REST API:

- Accept an OAuth access token from the environment and validate a canonical HTTPS instance origin. Disable redirects and proxies, bound timeouts and response sizes, and redact transport errors.
- Poll official `GET /api/v1/notifications` with `types[]=mention` and a bounded page size. Treat ids as opaque strings and follow only the validated same-instance `Link` header `rel="next"` cursor. Do not assume response ordering.
- Keep the cursor, bounded dedupe set, and bounded observed-reply-target set in memory only. The first poll is a bounded latest-page snapshot; later cycles walk backward through at most eight pages and 640 notifications, then reset to latest if a cap is reached. Document that restarts and retention boundaries can miss notifications and that duplicates remain possible.
- Send only as an explicit reply through official `POST /api/v1/statuses`. Require adapter send opt-in, an account allowlist, `mention:<account_id>`, and same-account `mention:<account_id>:<status_id>` for a status actually observed in an authenticated mention notification. Require the notification actor id to match the embedded status account id, authorize only references still present in the bounded observed-target set, and use an operator-selected official visibility, defaulting to `unlisted`.
- Keep attachments, media downloads, unsolicited posts, auto-reply, forwarding, webhooks, public listeners, relays, telemetry, and live-account test calls out of scope.
- Pause fail closed on malformed, oversized, authorization, permission, missing-resource, and permanent HTTP 3xx/4xx responses. Retry HTTP 408, HTTP 425, HTTP 429, HTTP 5xx, and transport failures with capped backoff, and clamp numeric `Retry-After` on rate-limit responses to 1 millisecond through 30 seconds when supplied.

## Consequences

- Owners must provide a valid instance origin and OAuth token with the official scopes required for their chosen operations.
- Polling is bounded per request and per backfill cycle but is not a durable event log. Downtime, instance retention, dedupe eviction, observed-reply-target eviction, and ambiguous send responses prevent exactly-once or gap-free claims.
- The official rate-limit page reviewed here documents limits and response headers but does not document a `429`/`Retry-After` contract. The adapter fails safely with bounded backoff when that header is absent and does not infer undocumented replay behavior.
- Automated tests use synthetic fixtures, injected transports, and local mock HTTP servers only. Live instance authorization and interoperability remain **未验证** until separately evidenced by the owner.

See the [Mastodon subsystem](../subsystems/emo-channel-mastodon.md) and the [official API guidelines](https://docs.joinmastodon.org/api/guidelines/).
