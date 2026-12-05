# 抖音官方接入方案（`douyin`）

设计状态：**方案已复核，适配器未实现，真实联调未做**。本文是 [三渠道索引](README.md) 的一页；所有“已接通”判断都必须等主人控制台权限与新的 ingress 架构决策到位后再下，当前公网 Webhook 因禁云中继约束 blocked。主体类型只是**连接授权条件**，不是“这个渠道能不能接”的前置结论，也不产生新的产品渠道。

## 1. 官方能力入口

| 入口 | 内容 | 证据 |
| --- | --- | --- |
| [小程序私信、群聊能力概述](https://developer.open-douyin.com/docs/resource/zh-CN/mini-app/develop/tutorial/open-capabilities/management/private-domain/private-and-group-message) | 私信 OpenAPI（发送、查授权用户、撤回）、群管理/群消息 OpenAPI、Webhook 事件、小程序组件；后台申请路径“开发者后台 → 设置 → 关联设置 → 抖音号管理” | **官方文档已确认** |
| [主动私信能力](https://developer.open-douyin.com/docs/resource/zh-CN/mini-app/develop/tutorial/open-capabilities/management/private-domain/auth-private-im) / [主动私信经营页](https://developer.open-douyin.com/docs/resource/zh-CN/mini-app/open-capacity/operation/private-account/private-message) | 用户按钮授权、授权事件、C 端同意后发送；具体额度与主体/账号当前资格需核验 | 能力流程=**官方文档已确认**；当前额度与账号资格=**需登录控制台核验** |
| [接收私信消息事件](https://developer.open-douyin.com/docs/resource/zh-CN/mini-app/develop/server/reach-marketing/instant-message/private-message/private-msg-webhook) | `im_receive_msg` / `im_send_msg`、字段列表、权限申请位置 | **官方文档已确认** |
| [发送私信消息](https://developer.open-douyin.com/docs/resource/zh-CN/mini-app/develop/server/instant-message/private-message/send-message) | 发送接口与 scene；当前窗口、频度、额度及精确地址需核验 | 能力/scene 口径**官方文档已确认**；页面正文、额度与精确地址=**需登录控制台核验** |
| [Webhooks 概述](https://developer.open-douyin.com/docs/resource/zh-CN/dop/develop/webhooks/summarize) / [事件列表](https://developer.open-douyin.com/docs/resource/zh-CN/dop/develop/webhooks/event-list) | 配置路径、`verify_webhook` challenge、5s/3 次重试、`X-Douyin-Signature`、`Msg-Id` 去重 | **官方文档已确认** |
| [接入 IM 消息收发能力](https://developer.open-douyin.com/docs/resource/zh-CN/mini-app/develop/tutorial/open-capabilities/management/im-messaging-access) | 私信/群聊能力接入流程 | **需登录控制台核验**（当前账号可见步骤为准） |
| [能力 FAQ](https://developer.open-douyin.com/docs/resource/zh-CN/mini-app/introduction/faqaboutcapabilities) | 上线后企业主体小程序有“私信/群聊”“IM 能力”，个人主体标“不支持” | **官方文档已确认**；这是能力条件，不是渠道判断 |
| [互动经营工作台](https://developer.open-douyin.com/docs/resource/zh-CN/mini-app/open-capacity/operation/operating-workbench) | 授权用户批量触达与内测状态；公开线索中的人数/频率/条数额度和费用当前未完整复核 | 能力入口=**官方文档已确认**；额度、费用和当前账号可用性=**需登录控制台核验** |
| [IM 能力分级下调公告](https://developer.open-douyin.com/forum/bulletin/post/653782daa551a11d4345229a) | 信用分 ≥80 可直接获得进阶能力 | **官方文档已确认**；当前应用信用分/存量应用状态=**需登录控制台核验** |

没有官方 Bot 长连接或通用私信轮询通道的公开证据：**未验证**（按 Webhook 设计，不宣称长连接存在）。

## 2. 认证与权限形态

- 主体/账号条件（只是连接条件）：已上线**企业主体**小程序；发送方为与小程序绑定的**同主体抖音企业机构账号**；个人主体小程序不能获得 IM 能力。主动授权还需经营者绑定企业机构账号并授权组件。**官方文档已确认**。
- 应用凭证：`client_key` / `client_secret` / `access_token` 由平台颁发；只写环境变量名，值不进仓库、不进日志。**官方文档已确认**（凭证形态）/工程要求。
- scope：私信 `im.direct_message`、撤回 `im.recall_message`；群管理 `im.group_fans.create_list`、群消息 `im.group_message`；主动授权组件另有 `im.direct_message.bind`。**官方文档已确认**。
- 用户授权：C 端在抖音端内主动私信授权页点“同意”后触发 `IM 主动授权` Webhook，之后才能按 `im_authorize_message` 场景发送；拒绝或撤销立即失效。**官方文档已确认**。
- Webhook：在“控制台 → 设置 → 开发配置 → Webhooks”填 URL；保存时 challenge 回显；签名校验用 `app_secret + 原始 body` 的 SHA-1。**官方文档已确认**。
- 新增应用能否开通、当前额度与费用：**需登录控制台核验** / **未验证**（公开页未给出费用结论）。公开索引/FAQ 中的具体频率、人数和条数只作核验线索，不作为已确认的当前额度或生产默认值。

## 3. 回调 / 轮询形态

- 入站：HTTPS Webhook，事件含 `im_receive_msg`、`im_send_msg`、`im_enter_direct_msg`、IM 主动授权、群消息/入群申请等。**官方文档已确认**。
- 字段：`from_user_id`、`to_user_id`、`content.conversation_short_id`、`content.server_message_id`、文本 `content.text`；`Msg-Id` 头用于去重。**官方文档已确认**。正文只在内存处理；持久化严格限于 emo-store 现有任务事实字段，不新增 opaque 消息引用或发送台账。
- 平台事件中的图片/视频等资源字段不代表 emo 默认接收附件；`attachment_receive = false`、`attachment_send = false`，默认不下载、不解码、不持久化、不发送。启用须单独能力、平台权限和主人明确确认。
- 传输约束：5 秒超时、共重试 3 次；网关必须验签后快速 ACK，失败返回可重试非 2xx。**官方文档已确认**。
- 出站：官方 HTTPS OpenAPI（发送、撤回、群消息），不经过任何中继。**官方文档已确认**。
- 没有官方私信长连接/轮询：**未验证**；本方案不依赖它。

## 4. 与 emo 架构的匹配度

| emo 约束 | 匹配方式 |
| --- | --- |
| 一个常驻 daemon 独占连接 | `douyin` 只作为一个渠道；一个连接 profile 对应一个小程序/经营账号；多 account 不拆产品渠道 |
| 客户端无状态、走本地 IPC | CLI/MCP 只发命令；不持有平台连接或凭证 |
| 正文不落盘 | Webhook body 只在内存验签/解密/标准化；持久化仅限 emo-store 当前任务事实字段，不新增消息引用、收件人记录或发送台账 |
| 禁云中继 | 生产公网 Webhook 当前 **blocked**；只允许同机/隔离私网合成 fixture，不使用 VPS 反代或第三方隧道（见[暂停边界](local-webhook-gateway.md)） |
| 出站官方 API | 发送/撤回/群消息都走官方 OpenAPI；每次须显式确认或命中主人预授权的窄范围策略 |
| fail-closed 能力 | 未授予 scope、缺少确认/有效策略或生产 ingress 被暂停时，不开放真实发送/入站能力 |
| 附件默认关闭 | `attachment_receive = false`、`attachment_send = false`；单独能力、平台权限与主人确认后才可启用 |
| 群聊与批量 | `group_ref` 与私信分列；批量发送走[出站确认与合规群发设计](compliance-bulk-send.md)，默认关闭 |

## 5. 最小验收标准

1. 用同机/隔离私网合成 fixture 验证 `verify_webhook` challenge 在验签通过后原样回显；签名错误的请求被拒且**不**回成功。报告只能写 fixture 验证，不能写生产 Webhook 已接通。
2. 收到一条合成 `im_receive_msg` 文本事件，能标准化事件类型；正文只进内存，持久化仅使用 emo-store 现有任务事实字段。
3. 无本次主人确认且无有效窄范围策略时，`send_in_session`、主动发送、群消息和附件发送全部拒绝；有确认或有效策略时才可在官方窗口内发送。
4. 主人撤销/过期自动回复策略、改变 scope 或关闭开关后，后续发送立即 fail-closed；入站正文不能扩大策略范围。
5. `im.direct_message` 未授予时 `send_in_session` 不存在；`im.group_message` 未授予时 `group_send` 不存在。
6. `attachment_receive` 与 `attachment_send` 默认均为 `false`；附件事件只识别为内存元数据并忽略，不下载、不解码、不落盘、不发送；缺少单独能力/权限/确认时仍拒绝。
7. fixture/daemon 不可用时调用方收到可重试非 2xx；队列满返回 429，不写磁盘 spool，也不建立持久化发送台账。
8. 磁盘、日志、trace、store 中搜不到合成正文、附件或密文；批次、收件人集合、确认令牌和发送记录不落盘；凭证全部来自环境变量名。
9. 公网 Webhook 在主人作出新授权与架构决策前保持 blocked；文档、CLI/MCP 和测试报告均不提供 VPS 反代或第三方隧道入口。
10. 渠道列表仍只有 `douyin` 一个条目；主体类型只出现在连接诊断。

## 6. 合规群发衔接

PoC 不限于 1:1：可在官方窗口内做逐条编排，但必须满足[出站确认与合规群发设计](compliance-bulk-send.md)的全部门禁。公开索引/FAQ 中出现过 `im_reply_msg` 24h/6 条、`im_enter_direct_msg` 30s/3 条与每日 Webhook 限制、`im_authorize_message` 每日 1 次/≤5000 人/每次 1–3 条、工作台 ≤100 授权用户/配置/每日 1 次/每次 ≤3 条等线索；当前可读正文未完整复核，所有具体额度与费用均为 **需登录控制台核验**，未核验前不得配置为生产默认值。群消息按 `group_ref` 单列，不开放任意用户广播。

## 7. 风险与复杂度

- 风险：主体/同主体账号/能力开通是硬连接条件；新增应用权限、信用分、额度与费用现状待核；5s/3 次重试要求快速 ACK 与幂等；公网 Webhook 在禁云中继约束下 blocked，不能以 VPS/隧道补位；群发/导流会触发风控。传输规则=**官方文档已确认**；账号状态/额度/费用=**需登录控制台核验**。
- 复杂度估计（设计估算，不是承诺）：网关+验签+事件标准化+发送适配器+幂等 3–5 人日；平台侧 1–2 周（已有资质更快）；群聊第二阶段 +2–3 人日。
- 不做：个人主体私有协议、客服外挂、爬取私信、绕过频控或关闭内容治理。

## 8. 阻塞与需要主人提供的最小条件

| 阻塞 | 最小条件 |
| --- | --- |
| 无法确认能力是否已开通 | 主人登录抖音开放平台，提供已上线小程序、同主体企业机构账号绑定、`im.direct_message`/`im.recall_message`（及群聊 scope）授予状态的**截图或文字确认**；不需要交出密码 |
| 无法确认当前发送接口/额度/费用 | 控制台中“发送私信消息”文档当前页与 scene/额度/费用说明；新增应用是否可开通的结论 |
| 工作台/服务私信 | 后台是否仍内测、是否允许新建配置、历史模板状态；公开页面或索引不等于当前授权 |
| 公网入站 | **blocked**：主人须先作出新的 ingress 授权与架构决策；当前仅允许同机/隔离私网合成 fixture，不提供 VPS 反代或第三方隧道（见[暂停边界](local-webhook-gateway.md)） |
| 发送确认 | 主人批准逐次确认流程，或提供默认关闭的窄范围自动回复策略模板、撤销责任与运行期审计要求 |
| 附件 | 默认保持关闭；如确需启用，主人另行批准附件能力、平台权限和确认流程 |
| 真实收发 | 测试企业与测试 C 端账号；首次验证不用真实用户私信 |
| 实施前置 | 主人批准 `AGENTS.md` webhook 例外与新的 ingress 架构；PR #12 合并后按公开契约绑定本地 ingress（本切片不依赖其接口） |
