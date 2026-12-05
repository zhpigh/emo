# 国内三渠道官方接入设计（抖音 / 快手 / 小红书）

本目录是**设计切片**，不是适配器实现，也不是“已接通”的声明。它回答三个问题：

1. 三个渠道各自有哪些**官方**入口、认证形态、回调形态和最小验收标准；
2. 在 **emo 不自营云中继**、正文不落盘的前提下，平台 Webhook 如何落到用户自部署入口；
3. 主人要求的**合规群发能力**如何在不绕过平台限制的前提下设计。

## 本切片的边界（先读）

- **当前 `master` 没有 webhook 基础。** 仓库当前仍有 `AGENTS.md` 的 “Do not add webhook mode or a public relay” 约束；PR #12（本地 loopback webhook foundation）尚未合并。本文只把“用户自有公网入口 → 本机私有 ingress → emo daemon”作为**目标架构**描述，不引用 PR #12 未合并的具体路径、配置变量、环境变量名或 HTTP 接口。实施前必须先由主人确认 `AGENTS.md` 的例外措辞与 ingress 形态。
- 渠道只有 `douyin`、`kuaishou`、`xiaohongshu` 三个产品渠道。**不按“企业主体 / 个人主体”拆渠道**；主体、资质、应用类型、专业号、客服类目、scope、ingress 都是内部 connection profile 的连接条件与诊断项，不是新的用户可见渠道，也不是“这个渠道能不能接”的前置结论。
- 所有渠道**只走官方开放平台 / 官方 OpenAPI / 官方 Webhook / 官方客服或小程序能力**。禁止个人号私有协议、hook/注入、爬取私信、营销灰产、绕过频控、代理账号池。
- **不自营云中继**：emo 不提供、不托管、不运营任何公网回调服务。默认只设计主人自有基础设施；第三方隧道不属于 emo 能力，若主人所说的“不做云中继”包含零第三方基础设施，则直接禁用该选项。
- **不落盘正文**：消息正文、解密后 payload、媒体、token、cookie、完整 query 只驻留内存；磁盘上只允许任务事实、HMAC opaque 引用、去重/发送台账元数据，且带保留期。
- 本文不写任何真实凭证、账号、密钥，只写环境变量**名称**与控制台权限项。

## 文档导航

| 文档 | 内容 |
| --- | --- |
| [抖音官方接入方案](douyin.md) | 小程序私信/群聊、主动授权私信、经营工作台、Webhook、scope、验收、阻塞 |
| [快手官方接入方案](kuaishou.md) | 开发者入驻、Webhook、客服消息能力、电商客服发送接口待核验项、验收、阻塞 |
| [小红书官方接入方案](xiaohongshu.md) | **最彻底路径：小程序客服收发闭环** + 三方客服授权扩展 + 聚光线索通知的边界 |
| [无云中继：本地 HTTPS 网关](local-webhook-gateway.md) | 用户自部署拓扑、证书/验签要求、执行步骤、ACK 与隐私契约 |
| [合规群发能力设计](compliance-bulk-send.md) | 触发主体、频率配额、显式确认、平台条款、审计、可关闭开关 |

## 证据标签

本文逐条使用以下三个标签，不用第三方资料冒充官方结论：

- **官方文档已确认**：本次复核在官方域名页面正文或官方站索引摘录取到明确原文；仍以主人控制台当前版本为准。
- **需登录控制台核验**：入口存在线索，但具体 scope、事件、额度、接口地址或开通状态只有账号持有者登录后台才能确认。
- **未验证**：公开官方正文没有取到，或只有第三方镜像/转述；不得据此实现真实发送。

## 结论速览

| 渠道 | 目标官方路径 | 入站形态 | 关键连接条件（不是产品前置结论） | 当前状态 |
| --- | --- | --- | --- | --- |
| 抖音 | 小程序私信 OpenAPI 收发；群聊 `group_ref` 单列；授权私信/工作台按额度编排 | HTTPS Webhook（`im_receive_msg` 等） | 已上线企业主体小程序、同主体企业机构账号、`im.direct_message` 等 scope、Webhook 配置权限、信用分/能力状态 | 官方文档最完整；真实联调待主人控制台与 ingress |
| 快手 | 官方 Webhook 传输 + 客服/电商客服官方发送能力 | HTTPS POST Webhook（`kwaisign`） | 企业开发者入驻审核、应用与 Webhook 配置权限、客服/电商客服类目、生产发送接口与会话接收事件 | **通用会话接收事件未在公开文档找到**；必须先核验，不能伪装双向已打通 |
| 小红书 | **小程序客服消息闭环**（接收 Webhook + 48h 官方发送）；三方客服授权作为扩展；聚光线索只作通知 | 加密 Webhook（GET 握手 + POST 密文） | 小程序客服消息推送配置、发送接口沙箱/权限、商家/专业号与三方客服授权状态、聚光主账户（仅线索） | 不走“只做线索通知”的降级路径；真实联调待主人控制台与 ingress |

三渠道共同点：**入站都得有公网可达 URL**，因此都需要用户自部署入口；**出站都走官方 OpenAPI**。emo 自己不监听公网、不终结公网 TLS、不运营中继。

## 通用产品模型

```text
Channel: douyin | kuaishou | xiaohongshu
  └─ ConnectionProfile（内部配置，不是产品渠道）
       ├─ auth_kind / application_type / scopes / capability manifest
       ├─ credential_refs（仅环境变量名与密钥引用）
       ├─ ingress_ref（用户自有公网入口）
       └─ status: disabled | needs_ingress | needs_permission | degraded | ready
```

能力默认 fail-closed：`challenge`、`inbound_event`、`send_in_session`、`recall`、`lead_notification`、`group_send` 等标志只有在平台能力有证据、scope 已授予、验签配置就绪后才生效；未核验能力不出现在 CLI/MCP 的可选项中。详见各渠道文档的“能力状态”小节。

## 实施顺序（本切片之后）

1. 主人确认 `AGENTS.md` 的 webhook 例外与用户自部署入口方案；PR #12 合并后再定义具体 ingress 绑定。
2. 按 [本地 HTTPS 网关](local-webhook-gateway.md) 搭好用户自有入口，用合成 fixture 完成握手、验签、快速 ACK、失败不假 ACK 的本地测试。
3. 按各渠道文档的最小条件开通权限，先做**传输与验签**，再做收发；未核验能力维持关闭。
4. 群发能力在 [合规群发设计](compliance-bulk-send.md) 的门禁、确认、审计和开关全部落地前不开放真实发送。

相关架构：[进程模型](../adr/0001-process-model.md)、[不持久化消息](../adr/0002-no-message-storage.md)、[安全边界](../security.md)、[子系统索引](../subsystems/README.md)。
