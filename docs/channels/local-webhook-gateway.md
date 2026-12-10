# 公网 Webhook 边界：本地合成 fixture 与 WhatsApp 用户网关

本文是 [三渠道设计索引](README.md) 的公共架构切片。**emo 当前不提供、不推荐也不部署公网 Webhook 入口。** WhatsApp 第一阶段的例外是：用户自行运营 Meta 所需的公网 HTTPS gateway，完成 challenge/验签/ACK 后，经本机私有 Unix socket 转发；该公网服务、TLS、域名、VPS/主机和 Meta 控制台配置均不属于 emo。仓库现在提供 `emo whatsapp gateway` 这个**独立进程**作为 loopback 端点，让主人不必自己写转发器：它只绑定 127.0.0.1，把未经改写的原始 method/query/body/签名头转发到 daemon 私有 socket，从不启动隧道、从不注册 Meta webhook、从不拥有公网设施。抖音、快手、小红书仍不提供公网路径，第三方隧道、云函数、托管转发或云中继仍禁止。

## 0. 当前决策与仓库状态（必须先读）

- 当前 webhook ingress 是 daemon 私有的 `0600` Unix-domain socket `run/webhook.sock`，位于 `0700` run directory 内；没有 TCP host/port、public listener、public relay 或 cloud relay。
- 该私有基础实现传输、能力交集、有界内存队列、重放去重和 fail-closed ACK；WhatsApp 适配器在此 socket 后执行 Meta raw-body HMAC 与严格文本事件解析。`DomesticChannelState` 仍是默认关闭的内部状态模型，不注册到 daemon，也不证明真实平台连通。
- 抖音、快手、小红书当前设计都依赖平台主动访问公网 HTTPS URL，生产路径仍 **blocked**。WhatsApp 不改变 emo 的边界：只有用户自建 gateway 可以承担公网回调，emo 只接收本机 Unix socket 转发；本文不替用户运营或批准该公网服务。
- 当前可执行的验证仅限通过私有 Unix socket 连接的同机**合成 fixture**，或后续另行批准的隔离私网测试入口。它不暴露公网、不经云端转发，也不能证明平台生产回调已打通。

## 1. 允许与禁止的拓扑

### 1.1 当前允许：同机合成 fixture

```text
合成 fixture 生成器（测试进程，无真实账号/凭证）
  │ HTTP/1.1 over Unix socket；原始 body/签名头可构造
  ▼
emo 私有本地 ingress（run/webhook.sock，0600）→ 常驻 emo-daemon
  │ 内存验签/解密/标准化/有界去重/内存队列
  ▼
合成 fixture 出站观察器（不访问真实平台）
```

关键点：

- 该拓扑只验证握手、验签、ACK、幂等和隐私边界，不是生产部署方案。
- 当前 fixture 直接连接私有 Unix socket；若未来另批隔离私网测试入口，它必须与公网隔离，不得把私网端口映射到公网，也不得使用云端 overlay 或隧道作为转发路径。
- emo daemon 只处理内存中的正文；测试入口不写 access log body、query、token、cookie。
- 平台请求不携带 emo 的本地 gateway token；测试入口在完成来源限制后注入本机跳。
- 合成 fixture、测试正文和测试凭证不得进入仓库或持久化测试产物。

### 1.2 当前禁止：emo 托管或云中继拓扑

```text
平台 → emo public listener / VPS / 云函数 / 第三方隧道 → emo
```

以上链路**暂停且不得作为当前方案实施**，即使 VPS、域名或隧道账号由主人自己持有；它们会把 emo 变成公网 listener 或云中继。WhatsApp 允许的唯一生产形状是用户自建 HTTPS gateway 自行承担平台 callback，再经同机私有 Unix socket 转发；emo 不创建、部署、注册或托管该 gateway。也不允许把 emo daemon 直接绑到 `0.0.0.0` 或把本机 TCP 端口映射到公网。

### 1.3 平台生产路径（blocked）

| 平台 | 生产入站需求 | 当前状态 |
| --- | --- | --- |
| 抖音 | 公网 HTTPS Webhook URL | **blocked**：没有不构成云端转发的公网入口方案 |
| 快手 | 公网 HTTPS Webhook URL | **blocked**：同上；通用会话事件另未验证 |
| 小红书小程序客服 | 公网 HTTPS Webhook URL | **blocked**：同上；三方客服/生产发送权限另需控制台核验 |
| WhatsApp Cloud | 用户自建公网 HTTPS gateway → 本机私有 Unix socket | **接缝已实现**：仓库提供 loopback-only 的 `emo whatsapp gateway` 独立进程；公网边缘、TLS、Meta subscription 与真实账号仍由用户提供并验证 |

## 2. WhatsApp 用户自建入口配置

用户在自己的 HTTPS 服务上配置 Meta callback URL（例如 `https://<your-domain>/whatsapp`），并让本机 forwarder 将请求转到 daemon 打印的 `run/webhook.sock`：

```sh
export EMO_WHATSAPP_VERIFY_TOKEN='choose-locally-and-keep-private'
export EMO_WHATSAPP_APP_SECRET='Meta-app-secret-in-daemon-environment'
export EMO_WEBHOOK_GATEWAY_TOKEN='random-local-forwarder-token'
export EMO_WEBHOOK_CONNECTIONS_JSON='[{"connection_id":"wa-main","channel":"whatsapp","enabled":true,"subject_type":"business_account","application_type":"cloud_api","ingress":{"configured":true},"capabilities":{"verified":true,"challenge":true,"inbound_event":true},"signing_secret_env":"EMO_WHATSAPP_APP_SECRET","platform_identity":"106540352242922"}]'
```

入口必须将 Meta 的原始 method、完整 query、未经改写的 body、`X-Hub-Signature-256` 头以及 `X-Emo-Gateway-Token` 转发到 `/v1/webhooks/whatsapp/wa-main`；不得解析后重新序列化 JSON，不得写 access log/body、query、phone number、token 或 cookie。GET challenge 应转发并返回 emo 的精确 challenge response；POST 只有在私有 socket 返回 `2xx` 后才向 Meta ACK，`401`/`400` 不重试为成功，`429`/`503` 保留 Meta 重试。用户负责 CA-issued TLS、域名、WABA `messages` subscription、进程权限和 gateway 的本地 Unix client；仓库不索要或接收真实 Meta 凭据。

仓库提供的 `emo whatsapp gateway` 正是这个入口的 loopback 端点，作为**独立进程**运行：

```sh
export EMO_WEBHOOK_GATEWAY_TOKEN='与 daemon 相同的本地转发令牌'
export EMO_WHATSAPP_APP_SECRET='Meta app secret'
emo whatsapp gateway \
  --certificate /path/to/fullchain.pem \
  --private-key /path/to/privkey.pem \
  --public-path /whatsapp --port 8443 \
  --connection-id wa-main
```

它只绑定 loopback，转发前先按未改写 body 验 Meta 签名，诊断只输出 method/status/字节数。`--connection-id` 是必填参数且**没有默认值**：上面的 `wa-main` 必须与主人自己 `EMO_WEBHOOK_CONNECTIONS_JSON` 里 `whatsapp` profile 的 `connection_id` 一致；两者都省略（既不给 `--connection-id` 也不设 `EMO_WHATSAPP_GATEWAY_CONNECTION_ID`）时 gateway 会在绑定前以 `MissingRequiredArgument` 退出。公网边缘（反代、端口转发、`cloudflared` 隧道）始终由主人自己运行：仓库**只写文档，绝不自动启动隧道**，也不提供 `--tunnel` 之类开关。详见 [emo-whatsapp-gateway 子系统](../subsystems/emo-whatsapp-gateway.md) 与 [ADR 0016](../adr/0016-whatsapp-per-contact-opaque-reference.md)。

## 3. 同机合成 fixture 的执行边界

1. **生成合成事件**：只使用虚构账号、合成正文和测试签名材料；不得抓取真实用户消息。
2. **构造平台形状**：按第 4 节官方传输形态构造 challenge、签名头、原始 body 和重试；无法确认的字段保持 `需登录控制台核验`，不得猜成生产契约。
3. **发送到测试入口**：当前仅连接 daemon 的私有 `run/webhook.sock`；任何后续隔离私网入口都不得从公网路由。
4. **内存处理**：验签基于未改写 body；解密、标准化、去重和队列全部在内存中进行。
5. **失败可重试**：只有 emo 明确返回 2xx 后才向 fixture 返回成功；禁止先回 200 再异步丢弃。
6. **无磁盘 spool**：队列满就失败，不能把正文、密文或媒体临时写盘。
7. **明确标注结果**：测试报告只能写“同机合成 fixture 验证通过”，不能写“平台已接通”。

## 4. 证书与本地鉴权要求

| 项 | 要求 | 证据 |
| --- | --- | --- |
| 生产公网证书 | 当前不部署；若未来重新授权公网 ingress，必须重新评审受信任 CA、SAN、TLS 和续期方案 | 当前公网路径=**blocked**；平台额外要求=**未验证** |
| 本地 fixture 传输 | 当前使用 HTTP/1.1 over Unix socket，不需要 TLS 或测试 CA；若未来另批隔离私网入口，再单独评审其 TLS 与来源限制 | 已合并的私有 webhook 基础 |
| 本地跳 | 当前使用私有 Unix socket `run/webhook.sock`；不提供 TCP 端口 | 已合并的私有 webhook 基础 |
| Gateway token | 由主人在测试入口与 emo 之间配置，走环境变量名引用；入口注入，日志中不出现 | 工程测试边界 |
| 来源限制 | 测试入口按 fixture 来源/签名做限制后才注入 token；不把 `X-Forwarded-For` 当作鉴权依据 | 工程测试边界 |
| 原始字节 | 验签必须基于未改写的 body 与完整 request target；代理不得压缩、重排 JSON、补空白 | 各平台验签规则（见下表） |

## 5. 逐平台握手与验签（协议参考，不是生产入口授权）

| 平台/路径 | 握手 | 验签与解密 | 成功响应 | 证据 |
| --- | --- | --- | --- | --- |
| 抖音 | 保存 URL 时平台发 `verify_webhook`，原样返回 `content.challenge` | `X-Douyin-Signature`：`app_secret + 原始 body` 的 SHA-1，恒定时间比较 | 按事件返回平台要求结构；5 秒超时，共重试 3 次；用 `Msg-Id` 去重 | **官方文档已确认** |
| 快手 | 保存 URL 时平台发 POST 合法性校验 | `kwaisign`（按官方附录算法）校验来源 | HTTP 200 且 `{"result":1}`；不保证顺序；`message_id` 随机，不可作业务幂等键 | **官方文档已确认**；具体超时=**未验证** |
| 小红书小程序客服 | GET 带 `signature`/`timestamp`/`nonce`/`echostr`；`token`、`timestamp`、`nonce` 字典序拼接后 SHA-1，原样返回 `echostr` | POST body 是密文 JSON，按官方加密方案用 `EncodingAESKey` 在内存解密 | 推荐回 `success`；5 秒无响应断开，共重试 3 次 | **官方文档已确认**；具体 AES 分组模式细节=**需登录控制台核验** |
| 小红书开放平台授权事件 | 不适用（HTTPS POST 事件推送） | `X-Xhs-Signature` = HMAC-SHA256(`X-Xhs-Timestamp` + `.` + 原始 body)，`webhookSecret` 做密钥，恒定时间比较，时间戳 ±5 分钟 | 5 秒内 200 `{"code":0,...}`；部分错误码停止重试，其余按官方 8 次退避重试 | **官方文档已确认**；该通道只有授权撤销/设备确认事件，**不是**通用 DM（见 [小红书方案](xiaohongshu.md)） |

注意：小红书**小程序客服的 Token/EncodingAESKey 验签**与**开放平台 `X-Xhs-*` 授权事件验签**是两套机制，不能互相套用；聚光线索的签名字段另需后台核验（**需登录控制台核验**）。

## 6. 网关转发契约（fail-closed）

以下契约适用于当前同机合成 fixture，以及未来获准的其他 ingress；当前只能由合成 fixture 验证。

- 未知连接、channel 不匹配、token 错、验签失败 → `401`，不回平台成功。
- 路径/头/体/normalized event 无法解析 → `400`。
- 能力未授予 → `403 capability_forbidden`；策略拒绝 → `403 policy_rejected`。批次中某一事件被策略拒绝时，同批其余事件仍会入队，已接受的会提交去重，平台重试时只重新提交被拒事件；整体响应仍不是成功。
- 验签与连接身份绑定通过后，适配器有意不转发的条目（例如出站投递状态回调、非文本消息、其他订阅字段的 change、超出重放窗口的消息、同批重复的消息 ID）只做元数据级计数，不转发、不记录、不落盘；同批的合法文本照常入队，只含这类条目的批次在不入队的情况下返回 2xx。只有携带 `messages` 字段的 change 才要求 `messaging_product` 与 `metadata.phone_number_id` 精确匹配连接身份；其他订阅字段的 change 不做身份绑定，理由是 emo 根本不处理这些入站切片，而不是它们缺少号码身份——它们的官方形状各不相同，其中 `history` 就带有这两个键。这类 change 只做结构与上限检查后计数忽略；将来若要支持其中某个字段，需为该字段单独补上绑定。结构畸形、验签失败、身份不匹配、批次超限仍整体拒绝。
- 队列满 → `429` + `Retry-After: 1`，平台按同一事件 ID 重试。
- emo 不可用、ingress 不存在、验证超时 → `503` + `Retry-After: 1`。
- 只有 emo 明确返回 2xx 后，入口才能向调用方返回成功；**禁止**先回 200 再异步丢弃。
- 入口不能把 socket 缺失、连接拒绝、超时、能力拒绝、队列满伪装成成功；要让调用方按其重试策略重试。
- 没有磁盘 spool：队列满就失败，不能把正文、密文或媒体临时写盘。

## 7. 隐私与默认能力验收清单

用合成 fixture（不含真实账号与凭证）跑通后逐项确认。清单区分两类结果：**整体拒绝**——整批返回非 2xx，调用方按其重试策略重试；**逐条忽略**——只跳过该条目并做元数据级计数，同批其余合法条目照常入队，整批结果不因此改变。逐条忽略只发生在适配器层，ingress 层本身不做时间戳校验。

「整体拒绝」与「整批是否入队」是两件事，不要混为一谈：

- **入队前的检查失败**（路径/头/体解析、token、连接身份、验签、批次上限、验证超时）发生在任何条目入队之前，此时整批确实不入队。批次上限由适配器判定（`entry[]`/`changes[]`/`messages[]` 条数），token、连接与路径判定由 ingress 层判定，验签、平台身份绑定与 body 解析由适配器判定。
- **部分条目已接受之后的拒绝**（策略拒绝、队列满、受理超时）发生在同批已有条目被接受并入队之后：这些兄弟条目保留在队列与去重表里，只有被拒的那条保持可重试，平台重试时也只重新提交它。整体响应仍不是成功（见第 6 节）。

- [ ] 握手 challenge 只在验签通过后回显。
- [ ] 篡改 body/签名头、错误 token、连接身份不匹配、批次超限被整体拒绝（`401`/`400`），不回平台成功；这类入队前的检查失败时整批不入队。
- [ ] 过期时间戳、重复消息 ID、非文本消息、其他订阅字段的 change 是适配器层的逐条条件：只忽略该条目并做元数据级计数，同批的合法文本照常入队，整批不因此被拒；整批只有这类条目时返回 2xx 且不入队。
- [ ] 重复事件 ID 不产生重复处理；重试使用同一幂等键。
- [ ] 磁盘、日志、trace、崩溃目录、store 中搜不到合成正文、密文或媒体。
- [ ] 持久化仅出现 `emo-store` 已有任务事实字段：`id`、`message_id`、`source`、`conversation_id`、`sender_hash`、`direction`、`status`、`size`、`kind`、`occurred_at`；没有新增消息引用、收件人台账、发送记录或批次表。
- [ ] 批次 ID、connection_id、确认令牌、收件人集合、发送台账等不入库、不进日志、不写文件，只驻留内存。
- [ ] `attachment_receive = false` 与 `attachment_send = false`；附件事件只允许在内存中识别为元数据并忽略，不下载、不解码、不落盘、不发送。
- [ ] 所有出站发送在无显式确认且无既有窄范围授权策略时被拒绝；自动回复策略过期或撤销后立即失效。
- [ ] daemon 或 ingress 不可用时，调用方收到可重试的非 2xx。
- [ ] 仓库里没有证书、隧道账号、平台 secret；只有环境变量名。

## 8. 阻塞与最小条件

| 阻塞 | 需要主人提供的最小条件 |
| --- | --- |
| 公网 Webhook 与禁云中继约束冲突 | 主人作出新的书面授权与架构决策，并更新仓库约束；在决策前保持暂停，不接受 VPS 反代或第三方隧道作为替代 |
| 真实平台适配器未实现 | 按渠道取得官方控制台证据后再实现验签、事件标准化与发送；当前内部状态模型不代表连通 |
| 平台侧无法登记 URL | 三个平台后台的 Webhook 配置权限与可填写 URL 的管理权限；这只解决平台配置，不解决当前公网 ingress blocker |
| 真实联调 | 测试账号、测试小程序/应用、沙箱开关；不得用真实用户私信做首次验证 |
| 本地 fixture | 同机测试进程、合成事件与测试签名材料；无需真实渠道凭证或公网地址 |

相关：[进程模型](../adr/0001-process-model.md)、[不持久化消息](../adr/0002-no-message-storage.md)、[安全边界](../security.md)、[渠道索引](README.md)。
