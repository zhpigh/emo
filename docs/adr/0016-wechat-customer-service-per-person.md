# ADR 0016: WeChat Customer Service is the official per-person WeChat path

- Status: Accepted for the first-stage offline contract
- Date: 2026-12-09

## Context

The Tencent iLink/ClawBot path implemented as the `wechat` channel binds one
bot identity and one conversation. It therefore cannot read the chat messages
of *different* people and cannot send a message to a *chosen* person. The
requirement — real-time per-person WeChat receive and per-person WeChat send —
has exactly one official Tencent route: 微信客服 (WeChat Customer Service) on
the WeCom platform.

WeChat Customer Service has three official calls on `qyapi.weixin.qq.com`:

1. **Inbound trigger.** The platform POSTs a signed, encrypted event callback
   to a public HTTPS callback URL. The body carries no message text; it names
   the customer-service account (`OpenKfId`) and hands back an encrypted
   callback `Token`.
2. **Inbound fetch.** `POST /cgi-bin/kf/sync_msg` returns the messages of one
   customer-service account. Each entry carries `external_userid`, which is the
   per-person identifier, plus `origin` (`3` = customer, `4` = system event,
   `5` = human agent in the WeCom client).
3. **Outbound.** `POST /cgi-bin/kf/send_msg` sends a text message to one chosen
   customer, addressed by `open_kfid` plus `external_userid`.

The access token comes from `GET /cgi-bin/gettoken` and is valid for 7200
seconds.

Two official hard limits govern the outbound path, and neither can be
bypassed: a customer message may only be answered within **48 hours** of that
customer's last write, and at most **5 messages** may be sent per
`(open_kfid, external_userid)` session. Messages sent by human agents in the
WeCom client consume the same allowance, and messages sent through the send
API are not returned by `sync_msg`, so the count must be conservative.

The public HTTPS entry point must be the owner's. `emo` must not own that
edge, and it must not run a relay, tunnel, VPS proxy, or cloud endpoint. The
existing owner-approved Webhook exception covers exactly this shape: an
owner-operated gateway forwards the untouched request to emo's private local
Unix ingress.

WeChat Customer Service also requires an enterprise entity: a registered
Enterprise WeChat account, enterprise verification, a bound channel account,
API access enabled in the console, and a created customer-service account.
That prerequisite cannot be created by a library.

## Decision

Implement an independent `emo-channel-wechat-kf` adapter with channel id
`wechat-kf` and display name `微信客服`. The id is distinct from the personal
WeChat channel `wechat` and from the WeCom channel `wecom`; the three share no
configuration, credentials, state, destination parsing, docs, or status
semantics.

**Inbound.** The adapter runs behind `emo-webhook`'s private Unix ingress and
implements the official WeCom callback contract: the signature is
`SHA1(sort(token, timestamp, nonce, encrypt))` over the *encrypted* payload,
the body is `AES-256-CBC(random(16B) || msg_len(4B) || msg || appid)` base64
encoded with the WeCom 32-byte PKCS#7 padding and the first 16 bytes of the
key as the IV, and the URL-verification handshake echoes the *decrypted*
`echostr`. The adapter then performs the official `sync_msg` pull itself, so
no second ingress is built. The pull is incremental: the cursor lives in
memory only.

**Outbound.** `kf/send_msg` sends text only. Every outbound message requires
a single-use owner approval bound to the channel, the destination, and the
body hash, with a five-minute lifetime, modelled on the iLink channel's
`prepare_send` / `validate_send_confirmation` /
`send_text_confirmed_with_admission` flow. The official window and allowance
are enforced **fail-closed before any request is made**: a closed window or an
exhausted allowance refuses the send with a value-free reason and never
silently attempts. The platform's own codes (`95001` count limit, `95002` and
`95024` time limit) are reported as the same two classes. No template
fallback, no delivery faking, no workaround for a closed window.

**Identity.** The AI addresses a person by an opaque per-person ref derived
from `external_userid` with an HMAC over the connection id, the
customer-service account, and the platform identifier. The same person writing
again produces the same ref; two different people produce different refs. The
raw `external_userid` lives in daemon memory only, is never on disk, never in
a log, never in an envelope, and never in an IPC or MCP response.

**The callback half and the channel half share one state.** The official
contract is split in two, so the callback adapter and the channel adapter must
agree on the per-person mapping. The daemon creates a runtime handle before it
configures the private ingress, registers the callback adapter against that
handle, and installs the connection's parts during the channel factory, which
runs under the exclusive home lock. A callback that arrives before the parts
are installed is refused as unavailable rather than acknowledged against a
half-initialized connection.

**The public edge stays the owner's.** `emo` opens no public TCP port, runs no
relay, tunnel, or VPS, and is never auto-started behind a gateway. The
gateway recipe is documented; it is never started by this repository.

**Fail closed and truthful.** Without credentials, a gateway, a callback
configuration, or an `open_kfid`, the channel reports an unavailable or
unverified state. It never claims a connected state and never produces a fake
empty success. The channel's readiness is `ImplementedButUnverified`: no real
WeChat Customer Service tenant has been used.

**MCP exposes start and status only.** It never exposes an access token, an
approval id, a confirmation code, or a message body. The WeChat Customer
Service send is driven from the owner-operated `emo` CLI, which is the surface
that produces and consumes the single-use approval.

## Consequences

- Owners who have a verified enterprise entity, an owner-operated public
  HTTPS gateway, and a configured callback can address a chosen customer by
  its opaque per-person ref, within the official 48-hour and 5-message
  limits.
- The channel cannot be used without the enterprise entity. The release
  notes state that v0.2.0 does not implement the WeChat Customer Service path
  and that landing it requires an enterprise entity; the first version does
  not promise availability.
- A customer who has not written within 48 hours cannot be answered. The
  refusal is explicit and value-free; no template or alternative route is
  substituted.
- The allowance is counted conservatively, so emo may refuse a send the
  platform would technically allow. That is the safe direction.
- Inbound depends on an owner-operated public HTTPS gateway. The private
  ingress has no public listener of its own.
- **The pull cursor and the ingress dedup are in memory only.** A daemon
  restart loses both, so the next callback re-pulls from the platform and a
  batch of messages may be processed a second time. This is a deliberate
  trade-off: persisting the cursor would add a durable state surface, and the
  cursor is not message content, so persisting it would have to be weighed
  against the no-persistence boundary rather than assumed free. Within one
  process the `event_id` is derived from the platform `msgid`, so a repeated
  delivery is de-duplicated there; across a restart it is not.
- Offline tests use synthetic fixtures. They prove the callback
  verification, the `sync_msg` parsing, the per-person ref stability, the
  fail-closed quota and window, the single-use approval, and the
  no-body-on-disk property. They do not prove a live tenant round trip, and
  the docs and the PR body say so.

See the [WeChat Customer Service subsystem](../subsystems/emo-channel-wechat-kf.md)
and the [channel capability matrix](../channel-capability-matrix.md).
