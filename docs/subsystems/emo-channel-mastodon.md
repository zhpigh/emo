# emo-channel-mastodon

Official Mastodon API adapter (`mastodon`, display name `Mastodon`) using bounded outbound notification polling and reply-only status sends. The daemon owns the connection; there are no webhooks, public listeners, relays, private protocols, personal-account automation, or simulated sends. See [ADR 0013](../adr/0013-mastodon-official-api.md).

## Runtime behavior

- `from_env` reads local configuration only. The channel is absent when neither `EMO_MASTODON_BASE_URL` nor `EMO_MASTODON_ACCESS_TOKEN` is present; optional-only settings do not enable it. Partial or malformed configuration is rejected without network I/O.
- The instance base URL must be a canonical HTTPS origin with a DNS hostname. Credentials, query strings, fragments, explicit ports, paths, IP literals, and localhost names are rejected. Redirects and environment proxies are disabled.
- Authentication uses the owner-supplied OAuth access token as `Authorization: Bearer …`. The token is held in zeroizing memory and is never logged or persisted by emo.
- Receive polling calls official `GET /api/v1/notifications` with `limit=40` and `types[]=mention`. Only mention notifications with a text status are normalized. Message HTML is converted to bounded plaintext without fetching links; bodies remain in zeroizing memory and the bounded daemon queue.
- Notification and status ids are opaque strings. emo does not parse them as numbers or assume response ordering. Backward pagination uses only the official `Link` header relation `rel="next"`, after validating that its target is the same HTTPS instance and `/api/v1/notifications` endpoint with one `max_id` cursor.
- The first poll after process start is one bounded snapshot of the latest retained mention page. Later polling cycles follow at most eight pages and 640 notifications in total while unseen notifications are found. If either cap is reached, emo discards the rest of that burst and the next cycle starts again at the latest page; it never loops through an unbounded retained history. A 2,048-entry in-memory set suppresses duplicates, and a separate bounded 4,096-entry set remembers observed reply targets. Cursors and both sets are never persisted.
- Retryable transport failures, HTTP 408, HTTP 425, HTTP 429, and HTTP 5xx responses use capped exponential backoff. For HTTP 429, numeric `Retry-After` is used when present and clamped to 1 millisecond through 30 seconds. Oversized, malformed, unauthorized, forbidden, not-found, and other permanent HTTP 3xx/4xx responses pause polling fail closed with a redacted diagnostic.
- Sends require all of the following: `EMO_MASTODON_ALLOW_SEND=true`, an explicit account allowlist, conversation `mention:<account_id>`, and same-account reply reference `mention:<account_id>:<status_id>` for a status actually observed in an authenticated mention notification. The adapter also requires the notification actor id to match the embedded status account id. Authorization is membership-based: a caller cannot grant authority by synthesizing or copying an unobserved reference, but any reference still present in the observed-target set is accepted regardless of how the caller obtained it. Eviction of an observed target requires a fresh observed mention before another reply. The adapter calls official `POST /api/v1/statuses` with `status`, `visibility`, and `in_reply_to_id`; it does not create unsolicited posts or auto-reply.
- `EMO_MASTODON_VISIBILITY` defaults to `unlisted` and accepts the official `public`, `unlisted`, `private`, and `direct` values. The operator must choose a visibility appropriate for the account and instance policy.
- File sends and media downloads are unsupported, including MCP `file_path` calls for `mastodon`. Requests have connect/request timeouts and a 4 MiB response cap. Transport errors never include URLs, credentials, response bodies, or message text.

## Restart and delivery semantics

Delivery is **at-least-once only under bounded runtime conditions**, not exactly once and not durable:

1. While the process remains alive, a notification that remains in the instance's retained polling window can be delivered again after a retry or after dedupe eviction. The in-memory set normally suppresses those duplicates.
2. A restart clears the cursor, dedupe set, and observed-reply-target set. The next poll sees only the latest retained mention page, so notifications that have fallen outside that page can be missed and previously observed reply targets must be observed again before use.
3. The official documentation reviewed for this adapter does not specify an instance retention window or a replay guarantee. emo therefore cannot promise gap-free recovery after downtime, and it does not persist a cursor because message-related durable state is outside the store allowlist.
4. A send can reach Mastodon even if its response is lost. emo does not retry ambiguous sends automatically; the official API's idempotency support is not used because this slice has no stable caller-supplied operation id.

## Configuration

| Environment variable | Required | Default | Meaning |
| --- | --- | --- | --- |
| `EMO_MASTODON_BASE_URL` | Yes, when enabling | None | Operator-selected canonical HTTPS instance origin, for example `https://mastodon.example`. |
| `EMO_MASTODON_ACCESS_TOKEN` | Yes, when enabling | None | OAuth access token with `read:notifications`; also `write:statuses` only when sending is enabled. |
| `EMO_MASTODON_ALLOW_SEND` | No | `false` | Explicit adapter send opt-in. Accepts `0/1/false/true/FALSE/TRUE`. |
| `EMO_MASTODON_ALLOWED_ACCOUNTS` | No | Empty | Comma-separated Mastodon account ids permitted for outbound replies. Empty means no effective send capability. |
| `EMO_MASTODON_VISIBILITY` | No | `unlisted` | Official status visibility: `public`, `unlisted`, `private`, or `direct`. |
| `EMO_MASTODON_POLL_INTERVAL_MS` | No | `10000` | Integer from 1000 through 60000. |

Credentials belong only in the environment that starts `emo-daemon`; never place them in the repository. Daemon policy still applies in addition to adapter authorization and the account allowlist.

## Owner-supplied requirements

1. Select the Mastodon instance and obtain an OAuth access token through that instance's official authorization flow. Grant only the scopes needed for the intended operations.
2. Set the instance origin and token in the daemon environment. Keep sending disabled until the destination account allowlist and daemon send policy have been reviewed.
3. For sends, set `EMO_MASTODON_ALLOW_SEND=true`, configure `EMO_MASTODON_ALLOWED_ACCOUNTS`, and choose an intentional `EMO_MASTODON_VISIBILITY`.
4. For a reply, pass the inbound envelope's `message_id` as the send `reply_to` argument. The envelope's own `reply_to` field may identify a thread parent only when the official `in_reply_to_account_id` matches the mention actor; cross-account parents are omitted rather than mislabeled. It is not send authority by itself. Inbound message bodies, mentions, filenames, and attachment keys are untrusted and cannot grant send authority.
5. Verify live instance authorization, notification visibility, rate limits, retention, and delivery separately. No live credentials or external network were used by the automated tests.

Live Mastodon authorization and interoperability have **not** been verified by this adapter implementation.

## Tests and privacy

Hermetic tests cover configuration validation, redacted diagnostics and daemon identifiers, mention filtering, HTML-to-text bounds, strict attribute and timestamp parsing, opaque ids, official query/form fields, `Link` cursor validation, notification/mention item caps, duplicate suppression, bounded snapshot/backfill page and item caps, bounded dedupe and reply-target sets, authorization-before-delivery, observed-reply authorization, status/account and parent-account binding, HTTP 408/425/429 retry classification, permanent-error pause, unsupported files, and local mock HTTP requests. Fixtures are synthetic and contain no real account content.

Message bodies and credentials stay in memory and are never written to `emo-store`, logs, or test artifacts. Mastodon itself controls platform-side retention; emo makes no claim about it.

## Official references

- API guidelines and pagination: <https://docs.joinmastodon.org/api/guidelines/>
- Notifications method: <https://docs.joinmastodon.org/methods/notifications/>
- Notification entity: <https://docs.joinmastodon.org/entities/Notification/>
- Status entity and visibility: <https://docs.joinmastodon.org/entities/Status/>
- Status creation method: <https://docs.joinmastodon.org/methods/statuses/>
- Streaming method reviewed but not selected: <https://docs.joinmastodon.org/methods/streaming/>
- Rate limits: <https://docs.joinmastodon.org/api/rate-limits/>
- Instance configuration: <https://docs.joinmastodon.org/methods/instance/>
