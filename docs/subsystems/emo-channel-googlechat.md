# emo-channel-googlechat

Official Google Chat API adapter (`googlechat`, display name `Google Chat`) using service-account JWT OAuth and bounded outbound REST polling. The daemon owns the connection; there are no webhooks, public listeners, private APIs, personal-account access, or simulated sends. See [ADR 0012](../adr/0012-google-chat-official-api.md).

## Runtime behavior

- `from_env` reads only local configuration and validates a private service-account JSON key before the channel is enabled. It performs no network access until daemon `connect` after the daemon acquires its home lock.
- Authentication exchanges a signed JWT assertion at the fixed official `https://oauth2.googleapis.com/token` endpoint. Separate least-privilege token caches are used for `chat.bot` sends and `chat.app.messages.readonly` polling.
- Polling is enabled only for explicitly configured `spaces/{space_id}` values. Each per-space polling pass is bounded to two pages / 200 messages, and the in-memory cursor advances without saving message bodies or history to disk. `spaces.messages.list` uses the documented `orderBy=ASC` value.
- Because the API's `createTime >` filter is exclusive, each completed pass resumes one nanosecond before the accepted timestamp. This bounded overlap catches later messages with the same `createTime`; a 2,048-entry in-memory message-ID set suppresses replays. Only references and timestamps are retained, never bodies.
- An expired or invalid page token is discarded and polling restarts from the safe timestamp cursor. Two restarts are allowed; a third consecutive invalid-token failure pauses that space with a redacted diagnostic until the daemon is restarted. A response over 4 MiB also pauses polling rather than retrying the same oversized page forever; restart after reducing load or investigating API access.
- The adapter filters bot senders, validates message/thread references, drops unsupported or oversized text, and holds text only in memory in the bounded queue and daemon ring. Malformed pages fail closed instead of advancing the cursor. Envelope metadata contains references only.
- Sends use official `spaces.messages.create`; success is returned only after the API provides a valid message resource. Reply targets must be threads in the destination space. File sends and downloads are unsupported, including MCP `file_path` calls for `googlechat`.
- Requests use fixed Google hosts, redirects are disabled, timeouts and response sizes are bounded, and transport errors redact URLs, response content, credentials, and message text. Authorization/configuration failures fail closed.
- HTTP 429 `Retry-After` is honored without the ordinary 30-second local backoff cap. The daemon shutdown signal cancels both in-flight requests and retry sleeps, so a long server-requested delay does not block shutdown. A delay outside the supported clock range pauses polling fail closed.

## Configuration

- `EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE`: owner-managed service-account JSON file; required when any Google Chat setting is supplied. On Unix the file must have mode `0600` or stricter and be at most 64 KiB.
- `EMO_GOOGLE_CHAT_SPACES`: optional comma-separated explicit space resource names (`spaces/{space_id}`); empty disables polling while retaining send capability.
- `EMO_GOOGLE_CHAT_POLL_INTERVAL_MS`: optional integer from 1000 through 60000, default 5000.

The key file is never placed in the repository. Diagnostics report field names and presence only, never key contents or paths.

## Owner-supplied requirements

1. Create and configure a Google Chat app using Google's official developer documentation.
2. Configure an authorized service account and grant the app the official Google Chat scopes required for app authentication, including `chat.bot` for sends and `chat.app.messages.readonly` for reads. Google Workspace policy and Chat app deployment must permit the target spaces.
3. Store the service-account JSON key outside the repository with private file permissions. Set `EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE` in the environment that starts `emo-daemon`.
4. Add comma-separated `spaces/{space_id}` resources to `EMO_GOOGLE_CHAT_SPACES` for receive polling, then restart the daemon. Sending targets use `spaces/{space_id}` and still requires daemon send policy to allow the destination.
5. Verify access using the real official service. No live credentials or network are needed for the automated tests.

Live Workspace authorization, app deployment, and delivery have **not** been verified by this adapter implementation.

## Privacy and limits

Message bodies exist in memory only and are never logged or persisted by emo. Never place message contents in test fixtures, benchmark artifacts, logs, or task facts. Google Chat itself controls platform retention; emo makes no claim about platform-side storage. Polling has a bounded page/message budget; busy spaces may require tuning the configured interval and should be monitored for platform quota limits.

## Official references

- Google Chat REST API: <https://developers.google.com/workspace/chat/api/reference/rest>
- Service-account OAuth JWT flow: <https://developers.google.com/identity/protocols/oauth2/service-account>
- `spaces.messages.list`: <https://developers.google.com/workspace/chat/api/reference/rest/v1/spaces.messages/list>
- `spaces.messages.create`: <https://developers.google.com/workspace/chat/api/reference/rest/v1/spaces.messages/create>
