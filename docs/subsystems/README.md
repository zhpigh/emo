# Subsystem index

One page per crate. Start with the [process model](../adr/0001-process-model.md)
and the [no-persistence decision](../adr/0002-no-message-storage.md).

| Crate | Responsibility |
| --- | --- |
| [emo-core](emo-core.md) | Domain types, envelope, errors, policy, redaction |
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
| [emo-bench](benchmark.md) | Benchmark harness for the five unified tools; SLO guard, canary scan |

Cross-cutting material:

- [Install and onboard local Harnesses](../install.md)
- [Security and untrusted content](../security.md)
- [Performance observability rules](perf-observability.md)
- [Performance: benchmarks, baselines, guards](../performance/README.md)
- [Feishu owner checklist](emo-channel-feishu.md#owner-supplied-requirements)
- [DingTalk owner checklist](emo-channel-dingtalk.md#owner-supplied-requirements)
- [QQ owner checklist](emo-channel-qq.md#owner-supplied-requirements)
- [WeChat owner checklist](emo-channel-wechat-desktop.md#owner-setup)
- [WeCom owner checklist](emo-channel-wecom.md#owner-supplied-requirements)
- [Isolated runtime host ADR](../adr/0003-isolated-runtime-host.md)
- [Benchmark harness and ratchet ADR](../adr/0004-performance-benchmark-harness.md)
- [No bodies in benchmark artifacts ADR](../adr/0005-no-body-persistence-in-bench-artifacts.md)
- [Performance SLO and canary gate ADR](../adr/0006-perf-slo-and-canary.md)
- [Lessons](../../LESSONS.md)
