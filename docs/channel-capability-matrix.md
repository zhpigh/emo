# Channel capability matrix

This matrix records emo implementation capability, not live platform authorization or delivery. Every channel is owned by the single resident daemon, uses explicit destination policy, and keeps message bodies out of persistence and logs. Live authorization remains **未验证** until owner evidence exists.

**Stage 1 acceptance scope:** the owner-approved Stage 1 scope is exactly six social channels — WeChat (`wechat` / 微信, official Tencent iLink/ClawBot opt-in beta), DingTalk (`dingtalk` / 钉钉), Feishu (`feishu` / 飞书), Telegram, WhatsApp Cloud (`whatsapp`), and Slack (`slack`) — plus one standard CLI / MCP / Skill / custom-script access layer (see [unified access](unified-access.md)). The table rows below that are outside that scope are still implemented and supported; they are simply not part of the Stage 1 acceptance set, and must not be described as missing or unimplemented.

| Channel id | Display name | Official API | Receive | Send text | Send file | Download | Current transport and limits |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `feishu` | 飞书 | Yes | Yes | Yes | No | No | Installed and explicitly enabled channel plugin only; official long connection + REST. Same-chat text, not a native referenced reply. |
| `dingtalk` | 钉钉 | Yes | Yes | Yes | Yes | Yes | Official Stream callbacks plus OpenAPI transport; same-destination response, not a native referenced reply |
| `qq` | QQ | Yes | Yes | Yes | Yes | Yes | Official QQ Bot gateway and OpenAPI v2 |
| `discord` | Discord | Yes | Yes | Yes | No | No | Official Bot Gateway and REST text messages |
| `wecom` | 企业微信 | Yes | Yes | Yes | No | No | Installed and explicitly enabled channel plugin only; official Intelligent Bot long connection, separate from WeChat |
| `wechat` | 微信 | Yes | Yes | Yes | No | No | Tencent iLink/ClawBot HTTPS JSON beta, user-scanned authorization, exact target allowlist and per-send approval; no groups/media; single-account inbound and one authorized outbound exercised 2026-12-09, real-account A/B verification still pending |
| `telegram` | Telegram | Yes | Yes | Yes | No | No | Official Bot API outbound long polling and text sends |
| `googlechat` | Google Chat | Yes | Yes | Yes | No | No | Official REST API polling and text sends |
| `matrix` | Matrix | Yes | Yes | Yes | No | No | Official Client-Server `/sync` polling and explicitly authorized text sends; send opt-in and send-room allowlist required |
| `mastodon` | Mastodon | Yes | Yes | Yes | No | No | Official notification mention polling and reply-only text sends; send opt-in and account allowlist required |
| `messenger` | Messenger | Yes | **No** | Yes | No | No | Official Page Messages Send API text replies; public HTTPS webhook inbound is blocked pending owner approval |
| `viber` | Viber | Yes | **No** | Yes | No | No | Official Bot API outbound text; public webhook ingress is paused |
| `slack` | Slack | Yes | Yes | Yes | No | No | Official Socket Mode events and Web API text sends |
| `email` | 邮件 | Yes | Yes | Yes | Yes | No | Official IMAP/SMTP accounts inside the unified email channel; per-send owner approval required |
| `teams` | Microsoft Teams | Yes | Yes | Yes | No | No | Official ACS Socket Mode plus REST text sends; replies unsupported |
| `x` | X | Yes | Yes | Yes | No | No | Official API v2 DMs; sends fail closed in MCP and require the human CLI confirmation flow |
| `wechat-kf` | 微信客服 | Yes | Yes | Yes | No | No | Official WeCom Customer Service API (`qyapi.weixin.qq.com`): encrypted signed callback → owner-operated HTTPS gateway → private Unix ingress → `kf/sync_msg` pull, and `kf/send_msg` to a chosen customer; text only, per-person opaque refs, at most 5 outbound messages per customer within 48 hours of that customer's last message, every send needs a single-use owner approval; requires a verified enterprise entity and is not verified against a real tenant |
| `line` | LINE | Yes | **No** | Yes | No | No | Official Messaging API push only; owner approval of the exact pending send is required |
| `whatsapp` | WhatsApp Cloud | Yes | Yes | Yes | No | No | Official Cloud API per-contact inbound plus per-send-approved outbound text; inbound arrives through the owner-operated HTTPS gateway → private Unix ingress and is addressed by a scoped opaque contact reference; every send needs one explicit single-use approval bound to the canonical destination and body hash; signed text events only, while status callbacks, non-text messages, other subscribed fields, and unusable items are counted as ignored metadata and never forwarded; no attachments |

`send_file` and `download` describe adapter implementation. A supported trait method does not bypass the daemon's file root, channel allowlist, conversation allowlist, size limits, or rate budget.

## Webhook-only foundation

`xiaohongshu` remains outside the implemented-channel registry: the current official mini-program customer-service slice verifies only the GET callback challenge. Encrypted POST callbacks, message receive, sends, and attachments fail closed. Production public ingress remains paused.

The private Webhook foundation accepts requests from an owner-operated HTTPS gateway over a `0600` Unix socket inside the `0700` run directory. It has no TCP/public listener, relay, tunnel, or VPS. `whatsapp` receive is **Yes** at the signed seam only after the owner configures Meta's public HTTPS callback and the connection profile; offline tests prove the signed seam, not live Meta delivery. The owner-operated edge itself is supplied as a separate loopback-only process (`emo whatsapp gateway`), never inside the daemon. See [emo-webhook](subsystems/emo-webhook.md#gateway-contract), the [WhatsApp Cloud gateway](subsystems/emo-whatsapp-gateway.md), and the [WhatsApp Cloud inbound contract](subsystems/emo-channel-whatsapp.md#exact-inbound-contract-and-user-owned-gateway).

## Registry source of truth

The onboarding registry in [emo-onboarding](subsystems/emo-onboarding.md) drives setup guidance and offline doctor capability reporting. When an adapter's implemented operations change, update the registry, this matrix, the adapter `ChannelInfo`, tests, and the owner guide together.
