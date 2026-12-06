# emo-channel-viber

Official Viber Bot API **outbound-only** adapter (`viber`, display name `Viber`). The daemon owns the connection and can send explicitly authorized text to an exact allowlisted Viber user after official-account readiness succeeds. Viber inbound normally requires a public HTTPS webhook, while public ingress is paused in emo, so this slice provides no listener, tunnel, proxy, relay, callback parser, or simulated receive. See [ADR 0014](../adr/0014-viber-official-outbound-only.md).

## Runtime behavior

- `from_env` reads local configuration and performs no network access. Daemon `connect` runs only after the exclusive per-home lock is acquired.
- Readiness calls the official `get_account_info` endpoint and requires a successful response with a valid account id. `ChannelInfo.connected` and sends remain fail closed until readiness succeeds.
- Sends use only official `send_message` to `https://chatapi.viber.com/pa/send_message`, with the bot token in `X-Viber-Auth-Token`. The request is text-only, includes the configured sender name, and succeeds only when Viber returns a positive `message_token`.
- The destination must be `user:<viber_user_id>`, and the extracted id must exactly match one entry in `EMO_VIBER_ALLOWED_RECEIVERS`. There is no wildcard, directory discovery, broadcast, group target, reply, file send, or download support.
- Text must be nonempty UTF-8 and at most 7,000 Unicode characters. Serialized requests are capped at 30,000 bytes, responses at 256 KiB, redirects are disabled, and transport diagnostics retain only error category or numeric code.
- `next_event()` remains pending until daemon shutdown. Returning immediately would make the daemon terminate Viber's inbound pump and would falsely look like a completed receive connection.
- `emo-webhook` is not registered for Viber. Its private Unix socket is a local user-owned gateway boundary, not a public Viber-reachable endpoint, and does not satisfy Viber's webhook prerequisite.

## Configuration

Set all three variables in the environment that starts `emo-daemon`; never put the token in the repository:

- `EMO_VIBER_BOT_TOKEN`: required official bot token. It is held in zeroizing storage and redacted from diagnostics.
- `EMO_VIBER_SENDER_NAME`: required sender display name, 1–28 Unicode characters with no control characters.
- `EMO_VIBER_ALLOWED_RECEIVERS`: required comma-separated list of 1–64 exact Viber subscriber user ids. Entries are opaque ASCII ids; whitespace around entries is trimmed, while wildcards, target syntax, separators, duplicates, and empty entries are rejected.

Any partial Viber configuration fails closed. Configuration presence does not prove that the account, bot, sender name, receiver subscription, or delivery is authorized.

## Owner-supplied requirements

Viber Bot API documentation version 7.3.0 was consulted from the official source below. The owner must complete platform-side setup; emo does not create bots or approve ingress.

1. Have an active Viber account on a supported platform and an active Bot API bot. Viber's documentation states that bots can only be created on commercial terms; application and approval are owner/Viber work.
2. Supply the bot token only through `EMO_VIBER_BOT_TOKEN` and choose an approved sender name. Record exact subscribed user ids for `EMO_VIBER_ALLOWED_RECEIVERS` only after an owner-managed subscription path has produced them.
3. Ensure each destination user has subscribed to the bot. `send_message` can message only subscribed users, and Viber provides no API to fetch all subscriber ids. Viber recommends recording `sender.id` from a `message` callback or `user.id` from a `subscribed` callback. An existing bot with known subscribers can be configured immediately; a fresh bot may remain unable to open its one-to-one conversation until a webhook is registered, so the owner must first establish an approved subscription path and obtain the receiver id rather than bypassing this prerequisite.
4. For a future inbound slice, obtain explicit owner approval for a public ingress path before implementing anything. The webhook must be a valid HTTPS URL with a trusted CA certificate; self-signed certificates are unsupported. Viber checks availability with a callback and requires HTTP 200.
5. A future `set_webhook` integration must account for mandatory `message`, `subscribed`, and `unsubscribed` events, optional event selection, and callback authentication with `X-Viber-Content-Signature` (HMAC-SHA256 over the raw JSON using the bot token as key). Viber may retry an unavailable webhook with exponential intervals, so any future receiver must remain idempotent and body-free on disk.

Public ingress is **paused**. This adapter does not call `set_webhook`, expose a public port, validate callbacks, or claim receive works. Live account authorization and real delivery are **未验证**; item 42 remains incomplete until an owner-approved inbound path exists.

## Privacy and limits

Message bodies exist only in memory and are never logged or persisted by emo. Envelopes and sent references contain metadata only. Viber controls platform-side retention; emo makes no claim about it. The exact receiver allowlist is an additional authorization boundary and does not replace the daemon's global/channel/conversation send policy. Attachments, replies, auto-reply, forwarding, telemetry, scraping, desktop automation, unofficial protocols, and live account calls in tests are out of scope.

## Tests

Unit and hermetic loopback mock-server tests cover official request paths, authentication header and JSON shape, readiness/send parsing, response and request bounds, redirect rejection, redacted API failures, exact allowlist enforcement, text-only restrictions, and pending-until-shutdown receive behavior. Testkit covers daemon lock-before-readiness ordering and a restart/disk/log canary scan. No test requires real Viber credentials or network access.

## Official references

- Viber REST Bot API, documentation 7.3.0: <https://developers.viber.com/docs/api/rest-bot-api/>
- `set_webhook`: <https://chatapi.viber.com/pa/set_webhook>
- `send_message`: <https://chatapi.viber.com/pa/send_message>
- `get_account_info`: <https://chatapi.viber.com/pa/get_account_info>
