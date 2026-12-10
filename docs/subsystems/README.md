# Subsystem index

One page per crate. Start with the [process model](../adr/0001-process-model.md)
and the [no-persistence decision](../adr/0002-no-message-storage.md).

| Crate | Responsibility |
| --- | --- |
| [emo-core](emo-core.md) | Domain types, envelope, errors, policy, redaction |
| [emo-api](emo-api.md) | Shared typed application layer, stable CLI envelope, and Stage 2 collaboration contract |
| [emo-plugin-host](emo-plugin-host.md) | Local package validation, lifecycle, bounded subprocess protocol |
| [emo-plugin-feishu](emo-plugin-feishu.md) | Independent Feishu channel executable |
| [emo-plugin-wecom](emo-plugin-wecom.md) | Independent WeCom channel executable |
| [emo-plugin-codex](emo-plugin-codex.md) | Independent Codex Harness planning executable |
| [emo-webhook](emo-webhook.md) | Private Unix-socket user-gateway ingress, verification framework, connection capability manifests, fail-closed domestic readiness model |
| [emo-daemon](emo-daemon.md) | Resident process, memory ring, bounded wait/subscribe IPC, routing, lazy plugin host |
| [emo-channel-feishu](emo-channel-feishu.md) | Feishu long connection and REST transport |
| [emo-channel-dingtalk](emo-channel-dingtalk.md) | DingTalk Stream callbacks and OpenAPI transport |
| [emo-channel-qq](emo-channel-qq.md) | Official QQ Bot gateway and OpenAPI v2 transport |
| [emo-channel-discord](emo-channel-discord.md) | Official Discord Bot Gateway and REST text channel |
| [emo-channel-wechat-ilink](emo-channel-wechat-ilink.md) | Official Tencent iLink/ClawBot direct text channel `wechat` / `微信` |
| [emo-channel-wechat-kf](emo-channel-wechat-kf.md) | Official WeChat Customer Service per-person channel `wechat-kf` / `微信客服`; 48-hour and 5-message limits enforced fail-closed; public HTTPS edge remains user-owned |
| [emo-channel-wechat-desktop](emo-channel-wechat-desktop.md) | Historical AX desktop connector; not a daemon send/receive provider and not loaded by the daemon |
| [emo-channel-wecom](emo-channel-wecom.md) | Official WeCom Intelligent Bot channel `wecom` / `企业微信` |
| [emo-channel-email](emo-channel-email.md) | Unified email channel over rustls IMAP/SMTP transports |
| [emo-channel-x](emo-channel-x.md) | Official X API v2 DMs with PKCE and confirmed sends |
| [emo-channel-slack](emo-channel-slack.md) | Official Slack Socket Mode channel and Web API text sender |
| [emo-channel-teams](emo-channel-teams.md) | Microsoft Teams ACS Socket Mode preview and Connector REST text sends |
| [emo-channel-telegram](emo-channel-telegram.md) | Official Telegram Bot API outbound long polling and text sends |
| [emo-channel-xiaohongshu](emo-channel-xiaohongshu.md) | Official Xiaohongshu mini-program customer-service GET challenge only; POST/send/media fail closed |
| [emo-channel-googlechat](emo-channel-googlechat.md) | Official Google Chat API polling and text sends |
| [emo-channel-line](emo-channel-line.md) | Official LINE Messaging API text push only with per-send owner confirmation; receive/reply fail closed pending approved public webhook ingress |
| [emo-channel-whatsapp](emo-channel-whatsapp.md) | Official WhatsApp Cloud API per-contact inbound plus per-send-approved outbound text; public HTTPS edge remains user-owned |
| [emo-whatsapp-gateway](emo-whatsapp-gateway.md) | Separate owner-operated loopback TLS gateway that forwards untouched Meta callbacks to the daemon's private Unix socket |
| [emo-channel-matrix](emo-channel-matrix.md) | Official Matrix Client-Server API sync and text sends |
| [emo-channel-mastodon](emo-channel-mastodon.md) | Official Mastodon API mention polling and reply-only text sends |
| [emo-channel-messenger](emo-channel-messenger.md) | Official Messenger Send API text replies; receive blocked |
| [emo-channel-viber](emo-channel-viber.md) | Official Viber Bot API outbound-only text sender; inbound remains blocked |
| [emo-channel-weibo](emo-channel-weibo.md) | Official Weibo configuration/readiness only; direct-message send and receive remain blocked |
| [emo-channel-bilibili](emo-channel-bilibili.md) | Corrected Bilibili messaging-adjacent taxonomy; shop chat, program-unverified live danmaku, and separate live WSS remain fail-closed |
| [emo-cli](emo-cli.md) | `setup`, `status`, `channels`, `send`, `recv`, `cancel-wait`, `connections`, `doctor`, offline email discovery, and audit fallback |
| [emo-email-onboarding](emo-email-onboarding.md) | Offline email provider registry, discovery policies, read-only preflight contracts |
| [emo-harness](emo-harness.md) | Official local stdio install contracts |
| [emo-mcp](emo-mcp.md) | Stateless stdio MCP proxy |
| [emo-store](emo-store.md) | Task facts only; no message body |
| [emo-onboarding](emo-onboarding.md) | Implemented-channel registry and side-effect-free offline diagnostics |
| [emo-audit](emo-audit.md) | Read-only isolation audit and ratchet guard |
| [emo-testkit](emo-testkit.md) | Fake channel, canary, injection fixtures |

Cross-cutting material:

- [Unified MCP/CLI/Skill access](../unified-access.md) — authoritative standard entry points and capability boundary
- [System architecture and staged evolution](../architecture-and-evolution.md)
- [Channel capability matrix](../channel-capability-matrix.md)
- [Domestic official channel designs: Douyin, Kuaishou, Xiaohongshu](../channels/README.md)
- [Bilibili official capability slice](../channels/bilibili.md)
- [Install and onboard local Harnesses](../install.md)
- [Plugin architecture and contract](../plugins/README.md)
- [Security and untrusted content](../security.md)
- [User-owned Webhook gateway contract](emo-webhook.md#gateway-contract)
- [Feishu owner checklist](emo-channel-feishu.md#owner-supplied-requirements)
- [DingTalk owner checklist](emo-channel-dingtalk.md#owner-supplied-requirements)
- [QQ owner checklist](emo-channel-qq.md#owner-supplied-requirements)
- [Discord owner checklist](emo-channel-discord.md#owner-supplied-requirements)
- [WeChat owner checklist](emo-channel-wechat-ilink.md#配置)
- [WeChat Customer Service owner checklist](emo-channel-wechat-kf.md#enterprise-entity-prerequisite)
- [WeCom owner checklist](emo-channel-wecom.md#owner-supplied-requirements)
- [Slack owner checklist](emo-channel-slack.md#owner-supplied-requirements)
- [Microsoft Teams owner checklist](emo-channel-teams.md#owner-supplied-requirements)
- [Microsoft Teams Socket Mode ADR](../adr/0012-microsoft-teams-acs-socket-mode.md)
- [Telegram owner checklist](emo-channel-telegram.md#owner-supplied-requirements)
- [Xiaohongshu owner checklist](emo-channel-xiaohongshu.md#official-facts-and-missing-facts)
- [Google Chat owner checklist](emo-channel-googlechat.md#owner-supplied-requirements)
- [LINE boundary and future inbound prerequisites](emo-channel-line.md#prerequisites-for-a-future-inbound-slice)
- [WhatsApp Cloud owner and inbound checklist](emo-channel-whatsapp.md#owner-supplied-outbound-requirements)
- [WhatsApp Cloud per-contact addressing](emo-channel-whatsapp.md#per-contact-addressing-in-practice)
- [Matrix owner checklist](emo-channel-matrix.md#owner-supplied-requirements)
- [Mastodon owner checklist](emo-channel-mastodon.md#owner-supplied-requirements)
- [Messenger owner checklist](emo-channel-messenger.md#owner-supplied-requirements)
- [Viber owner checklist](emo-channel-viber.md#owner-supplied-requirements)
- [Weibo official facts and blockers](emo-channel-weibo.md#official-facts-and-missing-facts)
- [Bilibili capability blocker](emo-channel-bilibili.md#minimum-owner-approval-before-implementation)
- [Isolated runtime host ADR](../adr/0003-isolated-runtime-host.md)
- [Unified email channel](emo-channel-email.md)
- [Unified email channel ADR](../adr/0004-unified-email-channel.md)
- [Shared access layer, JSON, and bounded wait ADR](../adr/0018-shared-access-layer.md)
- [Development RSI loop and metrics](../engineering/development-rsi.md)
- [Read-only Orca worker recovery](../engineering/worker-recovery.md)
- [Independent review checklist](../engineering/review-checklist.md)
- [Retrospective template](../engineering/retrospective-template.md)
- [Round 1 retrospective: PR #4–#12](../engineering/2026-12-05-retrospective.md)
- [Round 2 RSI report: PR #4–#13 evidence](../engineering/2026-12-06-rsi-round2.md)
- [Five-PR pilot roster](../engineering/dev-speed-pilot.json)
- [Isolation audit and guard](../isolation/README.md)
- [Isolation findings ledger](../isolation/findings.md)
- [Isolation audit ADR](../adr/0011-isolation-audit-and-guard.md)
- [Lessons](../../LESSONS.md)
