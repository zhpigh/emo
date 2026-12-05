# Subsystem index

One page per crate. Start with the [process model](../adr/0001-process-model.md)
and the [no-persistence decision](../adr/0002-no-message-storage.md).

| Crate | Responsibility |
| --- | --- |
| [emo-core](emo-core.md) | Domain types, envelope, errors, policy, redaction |
| [emo-plugin-host](emo-plugin-host.md) | Local package validation, lifecycle, bounded subprocess protocol |
| [emo-plugin-feishu](emo-plugin-feishu.md) | Independent Feishu channel executable |
| [emo-plugin-wecom](emo-plugin-wecom.md) | Independent WeCom channel executable |
| [emo-plugin-codex](emo-plugin-codex.md) | Independent Codex Harness planning executable |
| [emo-daemon](emo-daemon.md) | Resident process, memory ring, IPC, routing |
| [emo-channel-feishu](emo-channel-feishu.md) | Feishu long connection and REST transport |
| [emo-channel-dingtalk](emo-channel-dingtalk.md) | DingTalk Stream callbacks and OpenAPI transport |
| [emo-channel-qq](emo-channel-qq.md) | Official QQ Bot gateway and OpenAPI v2 transport |
| [emo-channel-wechat-desktop](emo-channel-wechat-desktop.md) | Opt-in WeChat channel `wechat` / `微信` desktop AX connector |
| [emo-channel-wecom](emo-channel-wecom.md) | Official WeCom Intelligent Bot channel `wecom` / `企业微信` |
| [emo-cli](emo-cli.md) | `setup`, `send`, `recv`, `doctor` fallback |
| [emo-mcp](emo-mcp.md) | Stateless stdio MCP proxy |
| [emo-store](emo-store.md) | Task facts only; no message body |
| [emo-testkit](emo-testkit.md) | Fake channel, canary, injection fixtures |

Cross-cutting material:

- [Install and onboard local Harnesses](../install.md)
- [Plugin architecture and contract](../plugins/README.md)
- [Security and untrusted content](../security.md)
- [Feishu owner checklist](emo-channel-feishu.md#owner-supplied-requirements)
- [DingTalk owner checklist](emo-channel-dingtalk.md#owner-supplied-requirements)
- [QQ owner checklist](emo-channel-qq.md#owner-supplied-requirements)
- [WeChat owner checklist](emo-channel-wechat-desktop.md#owner-setup)
- [WeCom owner checklist](emo-channel-wecom.md#owner-supplied-requirements)
- [Isolated runtime host ADR](../adr/0003-isolated-runtime-host.md)
- [Lessons](../../LESSONS.md)
