# 小红书官方接入方案（`xiaohongshu`）

设计状态：**主路径选官方小程序客服收发闭环；当前实现包含 GET 握手验签及仅内存的客服 typed contract，真实回调传输与发送仍未验证/关闭**。三方客服授权作为“最彻底”扩展；聚光线索只作通知，不作为 DM 替代。本文是 [三渠道索引](README.md) 的一页。主体、专业号、商家、服务商、聚光主账户都是内部连接条件，不拆出新的产品渠道，也不是“这个渠道能不能接”的结论。

## 1. 当前实现与目标路径

### 1.1 已实现：官方 GET 握手

`crates/emo-channel-xiaohongshu` 注册到 daemon 的私有 Unix-socket Webhook
registry，只实现 `Challenge`：

- 读取 `signature`、`timestamp`、`nonce`、`echostr`；
- 将配置的 Token、timestamp、nonce 字典序排序，无分隔符拼接后计算 SHA-1；
- 常量时间比较签名，成功后原样返回解码后的 `echostr`；
- 缺失、重复、未知、格式错误或超出本地防御上限的参数一律拒绝；
- 非 GET 请求在解析、解密、产生事件或 ACK 之前返回 `400`；加密 POST 不会收到假 `success`。

官方页面没有给出 timestamp 的单位、有效期、时钟容差或过期规则，也没有给出
nonce 的唯一性/重放规则。emo 不猜测“五分钟过期”等未文档化条件；本地参数上限
只是防御性限制，不是平台限额。详见
[小红书子系统实现文档](../subsystems/emo-channel-xiaohongshu.md)。

这只证明握手验证器可用，**不证明生产客服消息已接通**。

### 1.2 本切片新增：客服 typed contract（非传输）

`customer_service` 模块新增内存型契约：

- 明文回调 parser 仅接受官方字段中的 `text` 消息，拒绝未知字段，且明确要求调用方已经独立完成签名验证与解密；本项目尚未实现这些步骤，也未将 parser 接入 webhook adapter。官方只说明 `CreateTime` 单位为秒、未定义 epoch/时区，因此 parser 不猜测其语义，信封时间使用调用方提供的可信本机接收时间。
- `MsgId`、`FromOpenId`、正文和序列化发送 body 只在内存中处理；消息/会话/发送者标识转换为现有 webhook foundation 的 HMAC opaque reference。失败错误为固定枚举，不携带正文或平台原始值。
- 文本发送 builder 仅生成官方 endpoint 与业务 JSON，不发 HTTP；调用方须从可信本地状态提供显式审批决定，builder 将审批绑定单一 `openid` 与用户发起消息时间，并检查官方 48 小时窗口；入站正文不得产生审批。未确认公共参数位置，因此不生成可直接执行的请求。
- `CustomerServiceCapabilities` 报告仅表示本地合同代码存在；回调传输、生产 ingress 仍为 `BlockedUnverified`，附件为 `Disabled`。真实收发能力不变，仍未接通。

合成测试验证元数据规范化、正文 Debug 脱敏、畸形/未知字段/错误 app/非文本拒绝、单一收件人、无效文本与标识符，以及时间窗边界。没有真实账号、凭证、网络请求或生产回调参与；typed parser 不等于 callback fixture handler，也不证明平台授权。

### 1.3 目标：小程序客服消息闭环（优先）

| 入口 | 已确认内容 | 证据 |
| --- | --- | --- |
| [接收消息与发送消息](https://miniapp.xiaohongshu.com/doc/DC897608) | 客服消息/事件推送；`MsgId`/`FromOpenId`/`ToAppId`/`MsgType`/`CreateTime`；`text`/`image`/`video`/`item`/`order`；收到请求后 48h 内回复 | **官方文档已确认**；平台列出媒体类型不等于 emo 默认启用附件 |
| [消息推送配置](https://miniapp.xiaohongshu.com/doc/DC577113) / [消息推送](https://miniapp.xiaohongshu.com/doc/DC469488) | URL/Token/EncodingAESKey；GET 握手参数与 SHA-1 规则；POST 密文；推荐回 `success`；5s 超时、重试 3 次 | **官方文档已确认** |
| [发送客服消息](https://miniapp.xiaohongshu.com/doc/DC234367) | `POST https://miniapp.xiaohongshu.com/api/rmp/message/custom`；公共参数 `app_id`/`access_token`；业务字段 `openid`/`msg_type` 及条件字段 `content`/`pic_url`/`out_product_id`/`out_order_id`；响应 `success`/`msg`/`code`，`code=0` 成功 | **官方文档已确认**；参数放置与请求头仍缺失 |
| [客服消息概述](https://miniapp.xiaohongshu.com/doc/DC186586) | 小程序 `open-type="contact"` 入口；开发者自行调用接口收发；基础库 3.18.3+ | **官方文档已确认** |
| [获取应用调用凭证](https://miniapp.xiaohongshu.com/doc/DC010382) | `POST https://miniapp.xiaohongshu.com/api/rmp/token`；JSON 字段 `appid`/`secret`；响应 `data.access_token`/`expire_in`；有效期 2 小时 | **官方文档已确认**；本切片不申请 token、不使用凭证 |
| [发送客服消息](https://miniapp.xiaohongshu.com/doc/DC234367) / [错误码](https://miniapp.xiaohongshu.com/doc/DC270945) | `410401` 超出回复窗口；`410402` 客服下游消息数量超限；`410403` 发送异常；`400004` 请求过于频繁 | **官方文档已确认**；数值配额与退避细节未记录，不猜测 |

这条目标路径同时有官方入站与官方出站，是“最彻底”的最小基础；不走“只收线索、不能回消息”的降级方案。当前已落地 GET 握手和仅内存的客服 contract；POST 解密与真实发送保持关闭。

### 1.4 扩展：商业开放平台 / 三方客服授权

- [小红书商业开放平台](https://ad-market.xiaohongshu.com/) 是应用创建/OAuth/三方客服授权候选入口；当前公开正文未取到。具体授权入口、scope、会话窗口、可收发账号范围、生产发送接口与审核条件=**需登录控制台核验**。
- 只有拿到后台官方证据后，才能把能力从“小程序客服会话”扩到“已授权专业号/客服会话”；此前不宣称“小红书通用 DM 已接通”。**未验证**（公开证据不足）。

### 1.5 独立通知路径：聚光私信线索

- [聚光平台](https://ad.xiaohongshu.com/) →「工具 → 私信 API 对接 / 线索行业工具」为第三方资料一致指向的入口；主账户、Token、签名、字段、重试与审核=**需登录控制台核验**。
- 聚光 API 是**广告归因后的私信线索推送**，不是通用 DM 收发。emo 只可提供 `lead_notification` 入站事件，不提供据此向用户发 DM 的能力。**需登录控制台核验** / 非 DM 边界=**官方文档已确认**（官方公开页未给通用 DM）。

### 1.6 开放平台授权事件 Webhook（不要与客服混用）

- [开放平台 Webhook](https://openaccount.xiaohongshu.com/docs/webhook) 只描述 `authorization_revoked` 与 `device_authorization_confirmed` 等授权事件；`X-Xhs-Signature` 是 HMAC-SHA256(`timestamp + "." + raw body`)，±5 分钟，5 秒内 200。**官方文档已确认**。
- 它不是小程序客服消息，也不是聚光线索签名。不能用它证明“小红书私信已接通”。

## 2. 认证与权限形态

- 小程序客服：发送公共参数 `app_id` + `access_token`；消息推送配置 `URL` / `Token` / `EncodingAESKey`。值只通过环境变量注入，不进仓库。**官方文档已确认**；本切片只读取 GET 握手的 Token，不获取或使用 access token。
- 当前握手适配器只读取 `signing_secret_env` 指向的环境变量作为 Token；`EMO_WEBHOOK_GATEWAY_TOKEN` 是用户网关到 emo 私有 socket 的本地认证值，不是小红书 Token。
- 服务商代授权：`auth_access_token` / `auth_refresh_token`；服务商权限需后台/线下授权。**官方文档已确认** / 实际授权范围=**需登录控制台核验**。
- 商家/专业号：需要实际商家/专业号与小程序客服配置；是否必须企业主体、哪些资质可申请，当前公开页未给完整清单=**需登录控制台核验**。这是连接条件，不是产品渠道判断。
- 三方客服：企业专业号/推广资质、主账户、可授权账号与 scope 全部待后台核验。**需登录控制台核验**。
- 聚光线索：主账户、Token、签名密钥与配置权限待后台核验。**需登录控制台核验**。
- 发送接口的 `app_id`/`access_token` 究竟放在 query、header 还是 body，以及必需请求头=**官方公开页缺失**。在取得官方证据前不实现真实发送。

## 3. 回调 / 轮询形态

- 小程序客服入站目标形态：加密 HTTPS Webhook。GET 握手已实现：Token、timestamp、nonce 字典序拼接后 SHA-1 与 `signature` 比较，原样返回 `echostr`。**官方文档已确认 / 已实现**。
- POST body 为密文 JSON，需在内存解密；推荐回 `success`。5 秒无响应断开，共重试 3 次。**官方文档已确认 / 未实现传输**；本切片 parser 只消费另行验证/解密后的合成明文。
- POST 签名字段/公式、app-id 校验、AES 模式/填充、密钥派生、IV 与密文信封=**官方公开页缺失**。明文消息字段已由[接收消息与发送消息](https://miniapp.xiaohongshu.com/doc/DC897608)确认；本切片 parser 只覆盖其中 `text`。不借用通用开放平台解密文档猜测客服回调算法。
- 出站目标：收到客服消息后 48h 内调用官方客服发送接口。48h 窗口与 endpoint/body 字段=**官方文档已确认**；token 获取端点=**官方文档已确认**，本切片未使用；公共参数放置、授权 scope 与数值配额=**官方公开页缺失 / 未实现**。
- 聚光线索：官方候选为 POST 推送、HTTP 200 ACK、失败重试；签名字段与周期需后台确认。**需登录控制台核验**。
- 通用 DM 长连接/轮询：**未验证**，本方案不依赖。

## 4. 与 emo 架构的匹配度

| emo 约束 | 匹配方式 |
| --- | --- |
| 一个常驻 daemon 独占连接 | `xiaohongshu` 单渠道；小程序客服、三方客服、聚光线索是 connection profile 下的不同 capability，不是三个渠道 |
| 客户端无状态、本地 IPC | CLI/MCP 只发命令，不持有平台凭证 |
| 禁云中继 | 生产公网 Webhook 当前 **blocked**；只允许同机合成 fixture，不使用 VPS 反代或第三方隧道（见[暂停边界](local-webhook-gateway.md)） |
| 正文不落盘 | 密文/解密 body/媒体只在内存；持久化仅限 emo-store 当前任务事实字段，不持久化 opaque 引用、收件人记录或发送台账 |
| 出站确认 | 每次发送须主人显式确认或命中预授权窄范围策略；自动回复默认关闭，策略可撤销、可审计；当前发送未实现 |
| 附件默认关闭 | `attachment_receive = false`、`attachment_send = false`；单独能力、平台权限和主人确认后才可启用 |
| fail-closed | 已注册 adapter 对 GET 之外一律拒绝；未实现的 POST、发送、附件能力不会因 profile 中请求而生效；生产公网 ingress 被暂停时不开放真实入站 |
| 最彻底路径 | 主路径设计为小程序客服入站+48h 出站；当前已实现 GET 握手与仅内存 contract，不能以本地 contract 或握手通过冒充双向客服已打通 |

## 5. 最小验收标准

1. 用同机合成 fixture 验证 GET `echostr` 握手在 SHA-1 校验通过后原样回显；错误 `signature`、缺失/重复/未知/格式错误参数被拒绝。官方未给出 timestamp 过期规则，因此不把猜测的过期窗口写成验收条件。
2. 合成加密 POST 当前返回 `400`，不得解析未验证密文、产生事件或回 `success`。只有在官方回调签名与加密规格齐全后才实现内存解密与事件标准化；本切片 typed parser 只接受另行验证/解密后的合成明文，并拒绝未知字段。
3. 无本次主人确认且无有效窄范围策略时发送被拒；确认或策略有效后才在官方 48h 窗口内调用发送接口。重复 `MsgId` 不重复处理。当前发送能力关闭。
4. 自动回复策略默认关闭；未配置、过期、撤销、越界、权限变化或关闭开关后立即停止，入站正文不能扩大策略范围。
5. `attachment_receive` 与 `attachment_send` 默认均为 `false`；`image`/`video` 等事件只识别为内存元数据并忽略，不下载、不解码、不落盘、不发送；缺少单独能力/权限/确认时仍拒绝。
6. 小程序客服密钥/Token 只从环境变量读；磁盘、日志、trace、store 中搜不到合成正文、附件或密文明文对照；批次、收件人集合、确认令牌和发送记录不落盘，持久化仅限现有任务事实。
7. 聚光线索 fixture 返回 200 且签名校验通过（若主人选择该扩展），但 UI 明确显示“线索通知，不是 DM”，且不能据此获得 DM 发送许可。
8. 三方客服未授权或生产发送权限未核验时，不出现通用 DM 发送入口；渠道列表仍只有 `xiaohongshu`。
9. 公网 Webhook 在主人作出新授权与架构决策前保持 blocked；不提供 VPS 反代或第三方隧道入口。

## 6. 合规群发衔接

- 当前官方公开证据只支持**用户发起会话后的 48h 回复**；没有通用 DM 群发证据。**未验证**（群发额度/审核）。
- 聚光线索只作通知，不能作为发送许可；三方客服批量能力须在后台确认窗口、额度与内容审核后按[出站确认与合规群发设计](compliance-bulk-send.md)实现。**需登录控制台核验**。
- 禁止用个人号协议、爬取私信、客服外挂或导流灰产补齐。

## 7. 风险与复杂度

- 风险：客服加密与握手实现复杂，错误配置会导致重试/订阅失败；公开页未给完整回调密码学和发送认证规格；三方客服生产权限、额度/费用与聚光字段待核；公网 Webhook 在禁云中继约束下 blocked；内容风控与导流审核严格。
- 复杂度估计（设计估算）：小程序客服 PoC 3–5 人日；聚光线索适配 2–3 人日（权限已具备时）；平台侧 1–3 周。三方客服扩展取决于后台开放范围，不作时间承诺。

## 8. 阻塞与需要主人提供的最小条件

| 阻塞 | 最小条件 |
| --- | --- |
| 小程序客服未配置 | 主人提供 `app_id` 对应的客服消息推送配置权限（URL/Token/EncodingAESKey）、发送接口沙箱/权限、测试商家入口；不需要交出密钥值 |
| POST 回调规格缺失 | 官方消息加解密文档或控制台证据：签名字段/公式、app-id 校验、算法/模式/填充、密钥派生、IV、密文信封与解密后完整事件结构（含非 `text` 类型） |
| 发送认证规格缺失 | 官方已确认 token 获取端点/方法/凭据/响应；仍需 scope 名称、授权条件，以及发送接口 `app_id`/`access_token` 放置方式和必需请求头 |
| 无法确认主体/商家资质 | 后台资质/专业号/商家认证状态与客服入口是否可用的截图或文字确认 |
| “最彻底”三方客服 | 主人登录商业开放平台，提供三方客服授权入口、scope、可授权账号范围、会话窗口与生产发送接口官方文档 |
| 聚光扩展（可选） | 聚光**主账户**登录权限；「工具 → 私信 API 对接」入口、Token、签名与测试消息规格；只作线索通知 |
| 公网入站 | **blocked**：主人须先作出新的 ingress 授权与架构决策；当前仅允许同机合成 fixture，不提供 VPS 反代或第三方隧道（见[暂停边界](local-webhook-gateway.md)） |
| 发送确认 | 主人批准逐次确认流程，或提供默认关闭的窄范围自动回复策略模板、撤销责任与运行期审计要求 |
| 附件 | 默认保持关闭；如确需启用，主人另行批准附件能力、平台权限和确认流程 |
| 实施前置 | 私有 Unix-socket Webhook 基础与小红书 GET 握手适配器已实现；POST 解密、真实 provider、生产发送、附件和公网 ingress 仍未验证/未实现 |
