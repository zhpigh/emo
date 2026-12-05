# emo-plugin-wecom

`crates/emo-plugin-wecom` is an independently packaged channel plugin for the
existing official [`emo-channel-wecom`](emo-channel-wecom.md) Intelligent Bot
long-connection adapter.

The executable is `emo-plugin-wecom`. It preserves WeCom's separate channel id
`wecom` / 企业微信, credentials, state, and `user:`/`group:` destination
semantics. It does not share configuration or identity with WeChat.

The v1 plugin supports text receive/send and graceful shutdown. It uses only
the official outbound WSS connection. Attachments and media download remain
unsupported and fail closed.

See the [plugin contract](../plugins/contract.md) and
[WeCom subsystem](emo-channel-wecom.md) for credentials, platform limitations,
and owner setup.
