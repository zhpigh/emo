# 国内三渠道官方接入设计（抖音 / 快手 / 小红书）

本目录是**设计切片**，不是适配器实现，也不是“已接通”的声明。它回答三个问题：

1. 三个渠道各自有哪些**官方**入口、认证形态、回调形态和最小验收标准；
2. 在主人“所有渠道暂时不做云中继”的约束下，哪些 ingress 可以用于同机合成 fixture 测试，哪些公网 Webhook 路径必须暂停；
3. 主人要求的**合规群发能力**如何在不绕过平台限制、且所有出站发送都有确认或窄范围授权策略的前提下设计。

## 本切片的边界（先读）

- **私有 Webhook 基础已合并，但生产公网 ingress 仍暂停。** PR #12 已并入 `master`：当前实现只有 daemon 私有的 `0600` Unix-domain socket（`run/webhook.sock`），位于 `0700` run directory 内，没有 TCP/public listener。`DomesticChannelState` 仍是**内部状态模型**，不是平台适配器。小红书现有 `emo-channel-xiaohongshu` 只实现官方 GET 握手验签；抖音、快手没有平台适配器，三个渠道的 POST 入站、发送、附件与生产联网能力仍关闭。同机合成 fixture 可以验证传输与隐私边界，但不能写成“平台已接通”。
- **公网 Webhook 当前暂停。** 主人的约束是“所有渠道暂时不做云中继”，这不只排除 emo 自营服务，也排除用户自有 VPS 公网反代、第三方隧道和任何把公网请求转发到运行 emo 机器的云端路径。抖音、快手、小红书当前依赖的公网 HTTPS 回调因此全部 blocked，直到主人作出新的授权与架构决策；本切片不自行批准该例外。
- **当前只允许同机合成 fixture 测试。** 合成 fixture 通过 daemon 的私有 Unix socket 验证握手、验签、ACK 和隐私边界；当前没有隔离私网入口。该测试入口不得暴露公网，也不得经云端转发。它不能替代平台生产回调，也不得被描述为“已接通”。
- 渠道只有 `douyin`、`kuaishou`、`xiaohongshu` 三个产品渠道。**不按“企业主体 / 个人主体”拆渠道**；主体、资质、应用类型、专业号、客服类目、scope、ingress 都是内部 connection profile 的连接条件与诊断项，不是新的用户可见渠道，也不是“这个渠道能不能接”的前置结论。
- 所有渠道**只走官方开放平台 / 官方 OpenAPI / 官方 Webhook / 官方客服或小程序能力**。禁止个人号私有协议、hook/注入、爬取私信、营销灰产、绕过频控、代理账号池。公网 Webhook 暂停时，不得用这些方式补位。
- **所有出站发送默认需要确认或既有窄范围授权。** `send_in_session`、主动发送、群消息和 `bulk_send` 都适用；只有主人预先明确授权、限定范围且可撤销的自动回复策略才能免逐条确认。详见 [出站确认与合规群发](compliance-bulk-send.md#2-触发主体与确认边界)。
- **附件默认关闭。** 三个渠道的 `attachment_receive` 与 `attachment_send` 默认均为 `false`；平台支持图片、视频或文件不代表 emo 默认下载、解码、持久化或发送。启用必须另有能力、权限和主人明确确认。
- **不落盘正文，也不扩展存储白名单。** 消息正文、解密后 payload、媒体、token、cookie、完整 query 只驻留内存。持久化仅限 `emo-store` 已有任务事实字段：`id`、`message_id`、`source`、`conversation_id`、`sender_hash`、`direction`、`status`、`size`、`kind`、`occurred_at`。批次、连接、确认令牌、收件人集合、发送台账等不落入现有白名单的内容只驻留内存，不写入数据库、日志或文件。
- 本文不写任何真实凭证、账号、密钥，只写环境变量**名称**与控制台权限项。公开页面可访问、控制台入口存在或设计目标成立，都不等于已获授权、已实现或已真机验证。
- **本目录里唯一不属于上面三个渠道的页面是 [微信真实收发验收清单](wechat-real-account-acceptance.md)**。它不是国内三渠道的设计切片，而是个人微信官方 iLink 通道（`wechat`）的主人侧操作清单，和本目录其余页面的渠道范围无关：它只描述主人怎么在自己终端里做扫码登录和真实双号收发验收，本身**不是**验证证据。

## 当前实现切片

- 已合并的 `emo-webhook` 提供私有 Unix-socket ingress、gateway token、能力交集、有界内存队列、去重和 fail-closed ACK；基础 crate 本身仍不包含平台适配器。
- `emo-channel-xiaohongshu` 已注册到 daemon，但只实现官方 GET challenge 验签，`implemented_capabilities()` 仅返回 `Challenge`；POST 密文在解析/解密/ACK 前返回 `400`。
- 新增的 `DomesticChannelState` 为三个渠道提供默认关闭的内部状态模型，并固定 `DOMESTIC_PRODUCTION_INGRESS = Paused`。它不注册到 daemon，不发起网络请求，不暴露有效平台能力。
- `CapabilityManifest` 的 `attachment_receive` 与 `attachment_send` 默认均为 `false`，且分别要求 `inbound_event` 与 `send_in_session`。
- 尚未实现：抖音/快手平台适配器、小红书 POST 官方验签/解密与事件标准化、真实 provider、console scope/资质/费用核验、生产发送、附件处理、群发。生产入站仍受禁云中继约束阻塞。

## 文档导航

| 文档 | 内容 |
| --- | --- |
| [抖音官方接入方案](douyin.md) | 小程序私信/群聊、主动授权私信、经营工作台、Webhook、scope、验收、阻塞 |
| [快手官方接入方案](kuaishou.md) | 开发者入驻、Webhook、客服消息能力、电商客服发送接口待核验项、验收、阻塞 |
| [小红书官方接入方案](xiaohongshu.md) | **最彻底路径：小程序客服收发闭环** + 三方客服授权扩展 + 聚光线索通知的边界 |
| [哔哩哔哩官方能力切片](bilibili.md) | 主站客服 `SHOP_BA_CHAT`/`SEND_MSG`、所属项目待核验的 `OPEN_LIVEROOM_DM`、受限弹幕发送与独立直播 WSS 的权限和实现边界 |
| [公网 Webhook 暂停与本地合成 fixture 边界](local-webhook-gateway.md) | 禁云中继边界、Unix-socket fixture 拓扑、验签参考、ACK 与隐私契约 |
| [出站确认与合规群发设计](compliance-bulk-send.md) | 所有出站发送确认、自动回复策略、频率配额、平台条款、审计、可关闭开关 |
| [微信真实收发验收清单](wechat-real-account-acceptance.md) | 个人微信官方 iLink 通道（不在上面三个渠道之列）的**主人侧操作清单**：扫码登录、双账号真实收发往返、撤销与正文不落盘核对；**2026-12-09 真实跑过入站与出站各一次（第一次会话入站 2 条；第二次会话入站 1 条、出站 1 条，合计入站 3 条、出站 1 条，但分属两次独立扫码登录会话，且只涉及一个账号）；清单本身并未跑完，往返闭环仍未验证** |

## 证据标签

本文逐条使用以下三个标签，不用第三方资料冒充官方结论：

- **官方文档已确认**：本次复核在官方域名页面正文或官方站索引摘录取到明确原文；仍以主人控制台当前版本为准。
- **需登录控制台核验**：入口存在线索，但具体 scope、事件、额度、接口地址、费用或开通状态只有账号持有者登录后台才能确认。
- **未验证**：公开官方正文没有取到，或只有第三方镜像/转述；不得据此实现真实发送。

## 结论速览

| 渠道 | 目标官方路径 | 入站形态 | 关键连接条件（不是产品前置结论） | 当前状态 |
| --- | --- | --- | --- | --- |
| 抖音 | 小程序私信 OpenAPI 收发；群聊 `group_ref` 单列；授权私信/工作台按额度编排 | HTTPS Webhook（`im_receive_msg` 等） | 已上线企业主体小程序、同主体企业机构账号、`im.direct_message` 等 scope、Webhook 配置权限、信用分/能力状态 | 官方文档最完整；**公网 Webhook 在禁云中继约束下 blocked**；数值额度与费用需控制台核验；真实联调未做 |
| 快手 | 官方 Webhook 传输 + 客服/电商客服官方发送能力 | HTTPS POST Webhook（`kwaisign`） | 企业开发者入驻审核、应用与 Webhook 配置权限、客服/电商客服类目、生产发送接口与会话接收事件 | **通用会话接收事件未验证**；公网 Webhook blocked；不能伪装双向已打通 |
| 小红书 | **小程序客服消息闭环**（接收 Webhook + 48h 官方发送）；三方客服授权作为扩展；聚光线索只作通知 | 加密 Webhook（GET 握手 + POST 密文） | 小程序客服消息推送配置、发送接口沙箱/权限、商家/专业号与三方客服授权状态、聚光主账户（仅线索） | GET 握手验签已实现；POST 解密/发送未实现；公网 Webhook blocked；三方客服授权与生产发送权限需控制台核验；真实联调未做 |

三渠道共同点：**生产入站都得有公网可达 URL**，而当前没有任何不构成云端转发的公网入口方案，因此生产入站全部暂停；**出站仍只能走官方 OpenAPI**，并且每次发送都受确认或窄范围授权策略约束。emo 自己不监听公网、不终结公网 TLS、不运营中继。

## 通用产品模型

```text
Channel: douyin | kuaishou | xiaohongshu
  └─ ConnectionProfile（内部配置，不是产品渠道）
       ├─ auth_kind / application_type / scopes / capability manifest
       ├─ credential_refs（仅环境变量名与密钥引用）
       ├─ ingress_ref: local_fixture | private_test | paused_public_webhook
       ├─ attachment_receive = false
       ├─ attachment_send = false
       └─ status: disabled | needs_ingress | needs_permission | degraded | ready
```

能力默认 fail-closed：`challenge`、`inbound_event`、`send_in_session`、`recall`、`lead_notification`、`group_send`、`bulk_send`、`attachment_receive`、`attachment_send` 等标志只有在平台能力有证据、scope 已授予、验签/确认策略就绪后才生效；未核验能力不出现在 CLI/MCP 的可选项中。`send_in_session` 不会因为“属于会话回复”而免除确认；自动回复必须命中主人预先授权的窄范围策略。详见各渠道文档的“能力状态”与“最小验收标准”。

## 实施顺序（本切片之后）

1. 主人先决定是否重新授权公网 ingress 架构；在书面决策前，公网 Webhook 保持暂停，不部署 VPS 反代或第三方隧道。
2. 用已合并的私有 Unix-socket 基础与合成 fixture 完成握手、验签、快速 ACK、失败不假 ACK、附件默认关闭和正文不落盘测试；不接入真实平台。小红书 GET 握手已有实现，POST 仍 fail-closed。
3. 按各渠道文档的最小条件开通权限并取得官方证据，再实现对应平台能力；未核验 provider、scope、资质、费用和接口维持关闭。
4. 所有出站发送先实现“显式确认或既有窄范围 policy/allowlist”；群发能力还要在 [合规群发设计](compliance-bulk-send.md) 的批次确认、额度、审计和开关全部落地前保持关闭。

相关架构：[进程模型](../adr/0001-process-model.md)、[不持久化消息](../adr/0002-no-message-storage.md)、[安全边界](../security.md)、[子系统索引](../subsystems/README.md)。
