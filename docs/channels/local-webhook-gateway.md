# 公网 Webhook 暂停：本地合成 fixture 与 ingress 边界

本文是 [三渠道设计索引](README.md) 的公共架构切片。**当前不提供、不推荐也不部署公网 Webhook 入口。** 主人的约束是“所有渠道暂时不做云中继”；因此用户自有 VPS 公网反代、第三方隧道、云函数、托管转发和任何云端转发路径都不属于当前可选方案。

## 0. 当前决策与仓库状态（必须先读）

- PR #12 已合并：当前 `master` 的 webhook ingress 是 daemon 私有的 `0600` Unix-domain socket `run/webhook.sock`，位于 `0700` run directory 内；没有 TCP host/port、public listener、public relay 或 cloud relay。
- 该私有基础只实现传输、能力交集、有界内存队列和 fail-closed ACK，**没有抖音/快手/小红书平台适配器**。`DomesticChannelState` 仅是默认关闭的内部状态模型，不注册到 daemon，也不证明真实平台连通。
- 抖音、快手、小红书当前设计都依赖平台主动访问公网 HTTPS URL。该需求与“暂不做云中继”冲突，所以**生产公网 Webhook 路径全部 blocked**。只有主人重新授权 ingress 架构、并更新相应仓库约束后，才能重新设计；本文不自行批准该例外。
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

### 1.2 当前禁止：公网转发拓扑

```text
平台 → 公网 HTTPS URL → VPS/云函数/第三方隧道 → 私网跳 → emo
```

以上链路**暂停且不得作为当前方案实施**，即使 VPS、域名或隧道账号由主人自己持有。云端仍然承接并转发了平台请求，不符合字面约束。也不允许把 emo daemon 直接绑到 `0.0.0.0`、把本机端口直接映射到公网，或由 emo 代主人注册隧道/云服务。

### 1.3 平台生产路径（blocked）

| 平台 | 生产入站需求 | 当前状态 |
| --- | --- | --- |
| 抖音 | 公网 HTTPS Webhook URL | **blocked**：没有不构成云端转发的公网入口方案 |
| 快手 | 公网 HTTPS Webhook URL | **blocked**：同上；通用会话事件另未验证 |
| 小红书小程序客服 | 公网 HTTPS Webhook URL | **blocked**：同上；三方客服/生产发送权限另需控制台核验 |

## 2. 同机合成 fixture 的执行边界

1. **生成合成事件**：只使用虚构账号、合成正文和测试签名材料；不得抓取真实用户消息。
2. **构造平台形状**：按第 4 节官方传输形态构造 challenge、签名头、原始 body 和重试；无法确认的字段保持 `需登录控制台核验`，不得猜成生产契约。
3. **发送到测试入口**：当前仅连接 daemon 的私有 `run/webhook.sock`；任何后续隔离私网入口都不得从公网路由。
4. **内存处理**：验签基于未改写 body；解密、标准化、去重和队列全部在内存中进行。
5. **失败可重试**：只有 emo 明确返回 2xx 后才向 fixture 返回成功；禁止先回 200 再异步丢弃。
6. **无磁盘 spool**：队列满就失败，不能把正文、密文或媒体临时写盘。
7. **明确标注结果**：测试报告只能写“同机合成 fixture 验证通过”，不能写“平台已接通”。

## 3. 证书与本地鉴权要求

| 项 | 要求 | 证据 |
| --- | --- | --- |
| 生产公网证书 | 当前不部署；若未来重新授权公网 ingress，必须重新评审受信任 CA、SAN、TLS 和续期方案 | 当前公网路径=**blocked**；平台额外要求=**未验证** |
| 本地 fixture 传输 | 当前使用 HTTP/1.1 over Unix socket，不需要 TLS 或测试 CA；若未来另批隔离私网入口，再单独评审其 TLS 与来源限制 | 已合并的私有 webhook 基础 |
| 本地跳 | 当前使用私有 Unix socket `run/webhook.sock`；不提供 TCP 端口 | 已合并的私有 webhook 基础 |
| Gateway token | 由主人在测试入口与 emo 之间配置，走环境变量名引用；入口注入，日志中不出现 | 工程测试边界 |
| 来源限制 | 测试入口按 fixture 来源/签名做限制后才注入 token；不把 `X-Forwarded-For` 当作鉴权依据 | 工程测试边界 |
| 原始字节 | 验签必须基于未改写的 body 与完整 request target；代理不得压缩、重排 JSON、补空白 | 各平台验签规则（见下表） |

## 4. 逐平台握手与验签（协议参考，不是生产入口授权）

| 平台/路径 | 握手 | 验签与解密 | 成功响应 | 证据 |
| --- | --- | --- | --- | --- |
| 抖音 | 保存 URL 时平台发 `verify_webhook`，原样返回 `content.challenge` | `X-Douyin-Signature`：`app_secret + 原始 body` 的 SHA-1，恒定时间比较 | 按事件返回平台要求结构；5 秒超时，共重试 3 次；用 `Msg-Id` 去重 | **官方文档已确认** |
| 快手 | 保存 URL 时平台发 POST 合法性校验 | `kwaisign`（按官方附录算法）校验来源 | HTTP 200 且 `{"result":1}`；不保证顺序；`message_id` 随机，不可作业务幂等键 | **官方文档已确认**；具体超时=**未验证** |
| 小红书小程序客服 | GET 带 `signature`/`timestamp`/`nonce`/`echostr`；`token`、`timestamp`、`nonce` 字典序拼接后 SHA-1，原样返回 `echostr` | POST body 是密文 JSON，按官方加密方案用 `EncodingAESKey` 在内存解密 | 推荐回 `success`；5 秒无响应断开，共重试 3 次 | **官方文档已确认**；具体 AES 分组模式细节=**需登录控制台核验** |
| 小红书开放平台授权事件 | 不适用（HTTPS POST 事件推送） | `X-Xhs-Signature` = HMAC-SHA256(`X-Xhs-Timestamp` + `.` + 原始 body)，`webhookSecret` 做密钥，恒定时间比较，时间戳 ±5 分钟 | 5 秒内 200 `{"code":0,...}`；部分错误码停止重试，其余按官方 8 次退避重试 | **官方文档已确认**；该通道只有授权撤销/设备确认事件，**不是**通用 DM（见 [小红书方案](xiaohongshu.md)） |

注意：小红书**小程序客服的 Token/EncodingAESKey 验签**与**开放平台 `X-Xhs-*` 授权事件验签**是两套机制，不能互相套用；聚光线索的签名字段另需后台核验（**需登录控制台核验**）。

## 5. 网关转发契约（fail-closed）

以下契约适用于当前同机合成 fixture，以及未来获准的其他 ingress；当前只能由合成 fixture 验证。

- 未知连接、channel 不匹配、token 错、验签失败 → `401`，不回平台成功。
- 路径/头/体/normalized event 无法解析 → `400`。
- 能力未授予 → `403 capability_forbidden`；策略拒绝 → `403 policy_rejected`。
- 队列满 → `429` + `Retry-After: 1`，平台按同一事件 ID 重试。
- emo 不可用、ingress 不存在、验证超时 → `503` + `Retry-After: 1`。
- 只有 emo 明确返回 2xx 后，入口才能向调用方返回成功；**禁止**先回 200 再异步丢弃。
- 入口不能把 socket 缺失、连接拒绝、超时、能力拒绝、队列满伪装成成功；要让调用方按其重试策略重试。
- 没有磁盘 spool：队列满就失败，不能把正文、密文或媒体临时写盘。

## 6. 隐私与默认能力验收清单

用合成 fixture（不含真实账号与凭证）跑通后逐项确认：

- [ ] 握手 challenge 只在验签通过后回显。
- [ ] 篡改 body/签名头、重放过期时间戳、错误 token 全部被拒绝。
- [ ] 重复事件 ID 不产生重复处理；重试使用同一幂等键。
- [ ] 磁盘、日志、trace、崩溃目录、store 中搜不到合成正文、密文或媒体。
- [ ] 持久化仅出现 `emo-store` 已有任务事实字段：`id`、`message_id`、`source`、`conversation_id`、`sender_hash`、`direction`、`status`、`size`、`kind`、`occurred_at`；没有新增消息引用、收件人台账、发送记录或批次表。
- [ ] 批次 ID、connection_id、确认令牌、收件人集合、发送台账等不入库、不进日志、不写文件，只驻留内存。
- [ ] `attachment_receive = false` 与 `attachment_send = false`；附件事件只允许在内存中识别为元数据并忽略，不下载、不解码、不落盘、不发送。
- [ ] 所有出站发送在无显式确认且无既有窄范围授权策略时被拒绝；自动回复策略过期或撤销后立即失效。
- [ ] daemon 或 ingress 不可用时，调用方收到可重试的非 2xx。
- [ ] 仓库里没有证书、隧道账号、平台 secret；只有环境变量名。

## 7. 阻塞与最小条件

| 阻塞 | 需要主人提供的最小条件 |
| --- | --- |
| 公网 Webhook 与禁云中继约束冲突 | 主人作出新的书面授权与架构决策，并更新仓库约束；在决策前保持暂停，不接受 VPS 反代或第三方隧道作为替代 |
| 真实平台适配器未实现 | 按渠道取得官方控制台证据后再实现验签、事件标准化与发送；当前内部状态模型不代表连通 |
| 平台侧无法登记 URL | 三个平台后台的 Webhook 配置权限与可填写 URL 的管理权限；这只解决平台配置，不解决当前公网 ingress blocker |
| 真实联调 | 测试账号、测试小程序/应用、沙箱开关；不得用真实用户私信做首次验证 |
| 本地 fixture | 同机测试进程、合成事件与测试签名材料；无需真实渠道凭证或公网地址 |

相关：[进程模型](../adr/0001-process-model.md)、[不持久化消息](../adr/0002-no-message-storage.md)、[安全边界](../security.md)、[渠道索引](README.md)。
