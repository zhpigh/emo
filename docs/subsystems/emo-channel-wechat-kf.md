# emo-channel-wechat-kf

Official WeChat Customer Service (微信客服) adapter (`wechat-kf`, display name `微信客服`). This is the **per-person** WeChat channel: it reads the chat messages of different people in real time and lets the AI send a message to a chosen person. The daemon owns the channel and the private ingress; `emo-cli` and `emo-mcp` remain stateless clients over the local Unix socket. The public HTTPS callback is always user-owned and outside emo. See [ADR 0023](../adr/0023-wechat-customer-service-per-person.md) and the [channel capability matrix](../channel-capability-matrix.md).

This channel is distinct from the personal-WeChat channel `wechat` (official Tencent iLink/ClawBot opt-in beta) and from the WeCom channel `wecom` (official Intelligent Bot long connection). The three share no configuration, credentials, state, destination parsing, docs, or status semantics.

## Enterprise-entity prerequisite

WeChat Customer Service is only available to an enterprise. Landing this path requires all of the following, which no library can create:

1. A registered 企业微信号 (Enterprise WeChat account).
2. 企业验证 (enterprise verification) of that account.
3. A bound 视频号 (channel account) for the enterprise.
4. API access enabled in the WeCom console (**管理工具 → 微信客服 → API**).
5. A callback URL, a callback `Token`, and an `EncodingAESKey` configured on that account.
6. The application `Secret`, used to mint an access token.
7. A created 客服账号 (customer-service account), which yields the `open_kfid`.
8. A 客服链接 (customer-service link) for the customer to start a conversation.

Until those exist, the channel reports an unavailable or unverified state. It never claims a connected state.

## Implemented slice

### The official contract

- `from_env` reads only daemon environment variables and validates local configuration. It performs no network request and does not prove that the tenant is entitled, that the callback is registered, or that any message can be delivered.
- The access token comes from `GET https://qyapi.weixin.qq.com/cgi-bin/gettoken` and is valid for 7200 seconds. It is cached in memory, renewed five minutes before expiry, and never logged, never placed in an argument vector or a log line, and never written to disk.
- **Inbound trigger.** WeChat Customer Service POSTs a signed, encrypted event callback to the owner's public HTTPS gateway, which forwards the untouched request to emo's private local Unix ingress. The callback body carries **no message text**. The official WeCom callback crypto is implemented exactly: the signature is `SHA1(sort(token, timestamp, nonce, encrypt))` over the *encrypted* payload, compared in constant time; the body is `AES-256-CBC(random(16B) || msg_len(4B) || msg || appid)` base64 encoded, with the WeCom 32-byte PKCS#7 padding and the first 16 bytes of the AES key as the IV; the `EncodingAESKey` is base64-decoded to the 32-byte key.
- The URL-verification handshake answers the **decrypted** `echostr`, not the ciphertext. Echoing the ciphertext fails the official handshake.
- **Inbound fetch.** `POST https://qyapi.weixin.qq.com/cgi-bin/kf/sync_msg` returns the messages of one customer-service account. The adapter performs this pull itself after a verified callback, so no second ingress is built. The pull is incremental: the cursor lives in memory only and advances to the platform's `next_cursor`. When the platform sets `has_more`, the pull follows `next_cursor` for up to **10 pages**, so one callback does not leave messages waiting on the platform for a next callback that is not guaranteed to arrive. The page bound is finite on purpose: a platform that always claims more must not be able to hold the callback open forever. One pull per customer-service account runs at a time, because the cursor is the only record of where the next pull continues from and two overlapping pulls would consume the same batch twice — spending the customer's official allowance twice. The lock is per customer-service account, so different accounts pull independently.
- **Outbound.** `POST https://qyapi.weixin.qq.com/cgi-bin/kf/send_msg` sends a text message to one chosen customer, addressed by `open_kfid` plus `external_userid`. Text only in this slice; file sends and attachment downloads return explicit unsupported errors. Two official bounds are enforced locally, before the request: `text.content` is at most **2048 bytes**, and `msgid` is at most **32 bytes** with the charset `[0-9a-zA-Z_-]`. The platform **silently truncates** an over-long body and rejects an over-long `msgid` with `errcode 40058`, so a body that exceeds the limit is refused locally instead of being quietly shortened — otherwise the body the owner approved, the body the confirmation hash covers, and the body the customer receives would be three different bodies. The outbound `msgid` is built to the official rule — at most **32 bytes** with the charset `[0-9a-zA-Z_-]` — and it is checked locally before the request: the platform refuses a longer value with `errcode 40058`, so an over-long identifier would fail every single outbound message.
- The API host is pinned to `https://qyapi.weixin.qq.com`. There is no endpoint override, no proxy, and no redirect following. Transport diagnostics carry only a stable class and, where the platform supplies one, a numeric error code — never a response body, a customer identifier, a message body, or an access token.

### The two official hard limits, enforced fail-closed

These limits are **encoded, not merely documented**. They cannot be bypassed, and this slice does not work around them.

- A customer message may only be answered **within 48 hours** of that customer's last write. The window is measured from the platform's `send_time`, not from the moment emo processed the message, so a delayed pull can never extend a customer's reply window.
- The window is **fail-closed at every site**. An unusable platform timestamp — one that is not a real instant — opens **no** window rather than falling back to the processing instant, because substituting the processing instant would treat a possibly very old message as a fresh one. A timestamp ahead of emo's clock closes the window rather than opening it, because `now - last_write` would be negative and a negative number is not greater than the window. An implausible `send_time` is refused at the parse boundary, so it can never become a window anchor.
- At most **5 messages** per `(open_kfid, external_userid)` session. The count covers every message the customer can see: emo's own successful API sends, human agents' sends in the WeCom client (`origin = 5`, observed through `sync_msg`), and messages sent through the send API (which `sync_msg` does **not** return). emo therefore counts conservatively.
- The check runs **before any request reaches the platform**. A closed window or an exhausted allowance refuses the send with a value-free reason (`customer_window_closed`, `customer_quota_exhausted`) and never silently attempts.
- The platform's own codes are authoritative: `95001` (count limit) and `95002` / `95024` (time limit) are reported as the same two classes.
- There is no template fallback, no alternative route, and no faked delivery. A customer who has not written within 48 hours cannot be answered.

### Per-person identity

- The AI addresses a person by an opaque per-person ref: `opaque_` followed by 64 hexadecimal characters, derived with an HMAC over the connection id, the customer-service account, and the platform identifier.
- The same person writing again produces the **same** ref. Two different people produce **different** refs. The same platform identifier under another customer-service account, or on another connection, is a different person.
- The ref is *derived*, not stored, so it is stable across reconnects and process restarts for as long as the configured callback token and the customer-service account stay the same. It does not survive a change of the configured callback token, which deliberately breaks the mapping.
- The raw `external_userid` lives in daemon memory only. It never enters an envelope, a log line, an IPC message, an MCP response, a task fact, or any file. The opaque per-person ref is what leaves the process.
- The per-person registry is bounded (4096 people) and is expired with the official 48-hour window: every pull forgets the people whose window has closed, and every send expires the registry before it checks the window, so a person whose window has closed is *forgotten* rather than merely refused. A person whose platform timestamp is untrustworthy (a write in the future) is forgotten too. The mapping is therefore not retained past the window it belongs to.
- The **outbound** log lines redact the per-person ref exactly like the inbound ones do, so a per-person identifier never appears in the daemon's stderr for this channel. Both the "sent" line and the "recording failed" line are covered, and each is a separate log site with its own `conversation_id` field.

### One connection, two halves

The official contract is split in two, so the callback adapter and the channel adapter must agree on the per-person mapping. The daemon creates a runtime handle before it configures the private ingress, registers the callback adapter against that handle, and installs the connection's parts during the channel factory, which runs under the exclusive home lock. The two halves then share literally the same configuration, transport, and state objects. A callback that arrives before the parts are installed is refused as **unavailable** rather than acknowledged against a half-initialized connection.

### Outbound approval

- Every outbound message requires a single-use owner approval bound to the channel, the destination, and the body hash, with a five-minute lifetime. The approval id and confirmation code are never exposed through MCP.
- The approval does not transfer to another body or another destination: the body hash and the destination are both re-checked at send time, and the approval is consumed on use.
- `emo-cli` drives this flow. `emo-mcp` exposes start and status only; a `wechat-kf` send from MCP fails closed, because MCP can neither mint nor satisfy an owner approval.

### Privacy

- Message bodies exist only in daemon memory and the authorized outbound request. Nothing is written to `emo-store` (no body column exists and none is added), no body is logged, and no body reaches a test artifact.
- The disk guard runs the **real daemon** on a temporary home, drives a real signed and encrypted callback through the private Unix ingress, lets the daemon pull the messages and record the inbound fact, and then scans that whole home for the message body, the raw platform identifier, and the configured secrets. The scan targets the home the daemon actually used — `EmoPaths::from_home(...)` — so the store, the run directory, and the socket are all inside the scanned tree.
- The guard carries its own negative control on the same code: a file containing a canary is planted in the scanned tree, and the scanner must **report** it. A scanner that cannot find a known canary proves nothing, so the guard fails loudly in that case.
- Contact identifiers such as `external_userid` are **not** message bodies, but they are personal identifiers, and emo treats them the same way a body is treated: in-memory only, never on disk, never in a log, never in an envelope, never in an IPC or MCP response. The opaque per-person ref is what leaves the process; the mapping is cleared when the 48-hour window closes or the bounded registry evicts the entry.

### The public edge stays the owner's

`emo` opens no public TCP port, runs no relay, tunnel, or VPS, and is never auto-started behind a gateway. The supported path is:

```text
WeCom HTTPS callback -> owner's HTTPS gateway (forward the untouched request)
  -> owner's local forwarder over the private 0600 Unix socket
  -> emo-webhook bounded queue/dedup -> daemon memory ring/subscribers
```

The private socket path is printed by the daemon and lives under its `0700` run directory with `0600` permissions. The gateway must forward the original method, path, query string, and body, and pass the gateway token in `X-Emo-Gateway-Token`. Configure the gateway's route to `/v1/webhooks/wechat-kf/kf-main`. This repository documents the recipe and never starts it.

## Configuration

Set these only in the environment that starts `emo-daemon`; never put credentials in the repository, in a chat, in an issue, or in a pull request:

- `EMO_WECHAT_KF_CORP_ID`: required CorpID of the enterprise.
- `EMO_WECHAT_KF_CORP_SECRET`: required secret used to mint the access token.
- `EMO_WECHAT_KF_CALLBACK_TOKEN`: required callback `Token`, at most 32 alphanumeric characters.
- `EMO_WECHAT_KF_ENCODING_AES_KEY`: required callback `EncodingAESKey`, exactly 43 alphanumeric characters.
- `EMO_WECHAT_KF_OPEN_KF_ID`: required customer-service account id. It must match the account the callback names; a callback for another account is refused.
- `EMO_WEBHOOK_GATEWAY_TOKEN`: random owner-chosen token shared only between the user-owned gateway and the private Unix-socket forwarder.
- `EMO_WEBHOOK_CONNECTIONS_JSON`: metadata-only connection profile enabling the `wechat-kf` channel id, for example:

```json
[{"connection_id":"kf-main","channel":"wechat-kf","enabled":true,"subject_type":"enterprise","application_type":"customer_service","ingress":{"configured":true},"capabilities":{"verified":true,"challenge":true,"inbound_event":true},"signing_secret_env":"EMO_WECHAT_KF_CALLBACK_TOKEN","platform_identity":"ww-synthetic-corp"}]
```

Supplying only some of the five WeChat Customer Service variables is invalid: a partially configured channel is a configuration error, not a silent fallback. The offline doctor validates non-secret metadata without reading any secret value and always reports platform authorization as `not_checked`.

## Destinations

A destination is the opaque per-person ref carried by the inbound message, for example `opaque_<64 hex characters>`. A raw platform identifier is **never** a valid destination: the daemon refuses any destination that does not resolve to a known person, so the AI can only address someone it has actually heard from.

## Using it

```sh
# The first call creates a bounded in-memory approval and sends nothing.
emo send --channel wechat-kf --to opaque_<hex> --text "hello"

# The second call consumes that approval and delivers, if the official
# window and allowance allow it.
emo send --channel wechat-kf --to opaque_<hex> --text "hello" \
  --approval-id <id> --confirmation-code <code>
```

## Tests

Hermetic tests use synthetic fixtures only. They are an **offline self-check of properties against synthetic fixtures**, not a proof about the live platform. They cover the callback signature verification and decryption, the URL-verification handshake, the `sync_msg` parsing for customer, human-agent, and non-text entries, the per-person ref stability and separation, the fail-closed quota and window behaviour, the single-use approval and its binding to body and destination, and the absence of message bodies from the whole `EMO_HOME` after a real daemon receive. Negative controls exist for each: a forged signature, a tampered ciphertext, a callback signed for another tenant, a callback for another customer-service account, an approval replay, an approval transferred to another body or destination, an exhausted allowance, and a body that must not appear on disk.

**No real WeChat Customer Service tenant has been used.** The following are **未实测** — not tested against the live platform:

1. A real account round trip.
2. A real inbound message.
3. A real outbound closed loop.
4. The platform's own `95001` / `95002` / `95024` error behaviour.
5. The access-token caching and renewal against the real `gettoken`.
6. The callback crypto handshake against the real platform.

The exact console configuration, the platform's own error behaviour, and delivery are **not verified** by this implementation. The channel's readiness is `ImplementedButUnverified`.

## Official references

- WeCom customer-service callback contract and `kf/sync_msg`: <https://developer.work.weixin.qq.com/document/path/94670>
- WeCom customer-service message send (`kf/send_msg`): <https://developer.work.weixin.qq.com/document/path/94677>
- WeChat Customer Service API index (the `kf/send_msg` parameter table states the `msgid` bound quoted above): <https://kf.weixin.qq.com/api/doc/path/94744>
- WeCom access token (`gettoken`): <https://developer.work.weixin.qq.com/document/path/91039>
- WeCom callback signature and AES decryption: <https://developer.work.weixin.qq.com/document/path/90968>
