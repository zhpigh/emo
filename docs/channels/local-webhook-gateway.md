# 无云中继：用户自部署本地 HTTPS 网关

本文是 [三渠道设计索引](README.md) 的公共架构切片。它描述**用户自有基础设施**如何承接平台 Webhook，并把请求交给 emo 的本机私有 ingress；**emo 不提供、不托管、不运营任何云中继或公网回调服务**。

## 0. 当前仓库状态（必须先读）

- 当前 `master` 没有 webhook ingress：现有渠道都是出站连接，仓库 `AGENTS.md` 仍写 “Do not add webhook mode or a public relay”。本设计只有在主人明确批准该例外、且相关本地 ingress 基础合并后才可实施。
- PR #12（本地 loopback webhook 基础）尚未合并。本文**不引用其未合并的实现细节**：不假设具体 socket 路径、HTTP 路由、环境变量名或配置文件格式。下文中的 `127.0.0.1:18080`、`/v1/webhooks/...` 只是**示例占位**，不是 emo 的公开接口承诺。
- “loopback webhook”在本文中只表示：emo daemon 只在本机私有入口接收来自**用户自有网关**的已验签请求；不监听 `0.0.0.0`，不暴露公网端口。

## 1. 拓扑

```text
平台（抖音 / 快手 / 小红书）
  │ HTTPS POST / GET 握手（公网）
  ▼
用户自有公网入口：自有域名 + VPS 反代  或  主人明确接受的第三方隧道
  │ TLS 终结、来源限制、原始 body/签名头保留、快速 ACK 判定
  ▼
私有网络跳（WireGuard/Tailscale/同机回环；不是 emo 云服务）
  │
  ▼
本机网关转发器（127.0.0.1 示例端口；注入 gateway token）
  │
  ▼
emo 私有本地 ingress（形态以合并后的实现为准）→ 常驻 emo-daemon
  │ 内存解密/标准化/有界去重/内存队列
  ▼
官方 OpenAPI 出站（HTTPS）
```

关键点：

- 公网 TLS 在**用户控制**的入口终结；emo 不持有证书、不开放端口、不做 ACME、不运营中继。
- 从公网入口到本机可以走 WireGuard/Tailscale 等私网；第三方隧道属于主人自选方案，不是 emo 服务。
- emo daemon 只处理内存中的正文；网关不写 access log body、query、token、cookie。
- 平台请求不携带 emo 的本地 gateway token；token 由用户网关在完成来源限制后注入本机跳。

## 2. 两种可执行部署方案

### 方案 A（默认推荐）：主人自有域名 + 自有 VPS + 私网回传

适用：主人已有或愿意持有域名与一台 VPS。第三方基础设施不接触明文正文。

1. **域名与 DNS**：准备 `callback.example.com`（示例），A/AAAA 指向主人 VPS；开放 VPS 的 `80/tcp`（ACME）与 `443/tcp`。
2. **私网**：在 VPS 与运行 emo 的机器之间建立 WireGuard（示例网段 `10.9.0.0/24`：VPS `10.9.0.1`，本机 `10.9.0.2`）。emo 所在机器只发起出站握手，不开公网入站端口。
3. **公网反代**：在 VPS 上用 Caddy 自动申请证书。示例配置（占位域名/地址，需按实际替换）：

   ```caddyfile
   callback.example.com {
     # Caddy 默认 ACME HTTP-01/TLS-ALPN，自动续期
     reverse_proxy 10.9.0.2:18080
   }
   ```

   若使用 nginx，必须先配好 ACME 证书，再 `proxy_pass http://10.9.0.2:18080;`，并关闭 body/query 日志。不要在 VPS 上保存 emo 的正文或解密密钥。
4. **本机转发器**：在 `127.0.0.1:18080` 运行用户自有的轻量转发器，只接受来自私网地址 `10.9.0.1` 的请求，保留平台原始请求体字节、签名头与完整 request target，注入本地 gateway token，然后转发到 emo 私有 ingress。当前 master 没有 ingress，此转发器应先返回 `503`；待基础合并后按公开的 ingress 契约补齐转发目标。**不要自行实现 emo 内部协议或猜测未合并接口。**
5. **证书校验**：`openssl s_client -connect callback.example.com:443 -servername callback.example.com` 应显示受信任 CA 签发的证书、SAN 覆盖回调域名、TLS ≥ 1.2。ACME 续期失败要告警；不得使用自签证书作为平台回调地址（平台是否接受自签=**未验证**，按不接受处理）。
6. **平台登记**：在各开放平台后台把 Webhook URL 配置为 `https://callback.example.com/...`；URL 路径由主人网关与 emo ingress 的公开契约决定，本文不给未合并路径。
7. **日志与磁盘**：网关只记录 `connection_id`（或 opaque 引用）、事件类型、状态码、耗时；不记录 body、解密结果、签名密钥、完整 query、`Authorization`、`Cookie`。VPS 与本机都不要开启 body 落盘的调试代理。

### 方案 B（非默认）：主人自选隧道

适用：主人没有 VPS，明确选择隧道方案，并接受其基础设施可能看到正文/元数据。**若“不做云中继”指任何第三方基础设施，则禁用本方案，只允许方案 A。**

1. 在本机安装主人选择的隧道客户端（如 Cloudflare Tunnel、frp、ngrok 等），把公网 HTTPS 端点指向本机转发器的 `127.0.0.1:18080`。
2. 隧道客户端、账号、证书与配额由主人管理；emo 不安装、不运营、不为其可用性背书。
3. 必须在连接向导或运行手册中写明：第三方隧道可能终结 TLS 并看到消息正文/元数据；如果主人不接受，只能用方案 A。
4. 其余验签、ACK、隐私要求与方案 A 完全相同。

**不做**：把 emo daemon 直接绑到 `0.0.0.0`、把本机端口直接映射到公网、在仓库里托管证书/隧道凭证、由 emo 代主人注册第三方隧道账号。

## 3. 证书与本地鉴权要求

| 项 | 要求 | 证据 |
| --- | --- | --- |
| 公网证书 | 受信任 CA、SAN 覆盖回调域名、TLS ≥ 1.2（优先 1.3）、自动续期 | 工程要求；平台是否额外要求 mTLS/客户端证书=**未验证** |
| 自签证书 | 默认不接受，不用于平台回调 | **未验证**（按平台通用实践 fail-closed） |
| 本地跳 | 用私有 Unix socket 或仅 `127.0.0.1` 的端口；后者必须由本机防火墙保证不可从 LAN 访问 | 工程要求 |
| Gateway token | 由主人在网关与 emo 之间配置，走环境变量名引用；网关注入，日志中不出现 | 工程要求 |
| 来源限制 | 网关按平台来源/签名做限制后才注入 token；平台转发的 `X-Forwarded-For` 不当作鉴权依据 | 工程要求 |
| 原始字节 | 验签必须基于未改写的 body 与完整 request target；代理不得压缩、重排 JSON、补空白 | 各平台验签规则（见下表） |

## 4. 逐平台握手与验签

| 平台/路径 | 握手 | 验签与解密 | 成功响应 | 证据 |
| --- | --- | --- | --- | --- |
| 抖音 | 保存 URL 时平台发 `verify_webhook`，原样返回 `content.challenge` | `X-Douyin-Signature`：`app_secret + 原始 body` 的 SHA-1，恒定时间比较 | 按事件返回平台要求结构；5 秒超时，共重试 3 次；用 `Msg-Id` 去重 | **官方文档已确认** |
| 快手 | 保存 URL 时平台发 POST 合法性校验 | `kwaisign`（按官方附录算法）校验来源 | HTTP 200 且 `{"result":1}`；不保证顺序；`message_id` 随机，不可作业务幂等键 | **官方文档已确认**；具体超时=**未验证** |
| 小红书小程序客服 | GET 带 `signature`/`timestamp`/`nonce`/`echostr`；`token`、`timestamp`、`nonce` 字典序拼接后 SHA-1，原样返回 `echostr` | POST body 是密文 JSON，按官方加密方案用 `EncodingAESKey` 在内存解密 | 推荐回 `success`；5 秒无响应断开，共重试 3 次 | **官方文档已确认**；具体 AES 分组模式细节=**需登录控制台核验** |
| 小红书开放平台授权事件 | 不适用（HTTPS POST 事件推送） | `X-Xhs-Signature` = HMAC-SHA256(`X-Xhs-Timestamp` + `.` + 原始 body)，`webhookSecret` 做密钥，恒定时间比较，时间戳 ±5 分钟 | 5 秒内 200 `{"code":0,...}`；部分错误码停止重试，其余按官方 8 次退避重试 | **官方文档已确认**；该通道只有授权撤销/设备确认事件，**不是**通用 DM（见 [小红书方案](xiaohongshu.md)） |

注意：小红书**小程序客服的 Token/EncodingAESKey 验签**与**开放平台 `X-Xhs-*` 授权事件验签**是两套机制，不能互相套用；聚光线索的签名字段另需后台核验（**需登录控制台核验**）。

## 5. 网关转发契约（fail-closed）

- 未知连接、channel 不匹配、token 错、验签失败 → `401`，不回平台成功。
- 路径/头/体/normalized event 无法解析 → `400`。
- 能力未授予 → `403 capability_forbidden`；策略拒绝 → `403 policy_rejected`。
- 队列满 → `429` + `Retry-After: 1`，平台按同一事件 ID 重试。
- emo 不可用、ingress 不存在、验证超时 → `503` + `Retry-After: 1`。
- 只有 emo 明确返回 2xx 后，网关才能向平台返回成功；**禁止**先回 200 再异步丢弃。
- 网关不能把 socket 缺失、连接拒绝、超时、能力拒绝、队列满伪装成平台成功；要让平台按其重试策略重试。
- 没有磁盘 spool：队列满就失败，不能把正文临时写盘。

## 6. 隐私验收清单

用合成 fixture（不含真实账号与凭证）跑通后逐项确认：

- [ ] 握手 challenge 只在验签通过后回显。
- [ ] 篡改 body/签名头、重放过期时间戳、错误 token 全部被拒绝。
- [ ] 重复事件 ID 不产生重复处理；重试使用同一幂等键。
- [ ] 磁盘、日志、trace、崩溃目录、store 中搜不到合成正文。
- [ ] 落盘只有 opaque/HMAC 引用、事件类型、状态码、批次元数据，且有保留期。
- [ ] 网关日志无 body、query、token、cookie、原始平台 ID。
- [ ] daemon 或 ingress 不可用时，平台侧收到可重试的非 2xx。
- [ ] 仓库里没有证书、隧道账号、平台 secret；只有环境变量名。

## 7. 阻塞与最小条件

| 阻塞 | 需要主人提供的最小条件 |
| --- | --- |
| `master` 无 webhook ingress，仓库规则禁止 webhook | 明确批准 webhook 例外；合并/确认 ingress 公开契约后再做绑定（本文不依赖 PR #12 接口） |
| 没有公网入口 | 自有域名 + VPS（方案 A），或书面接受第三方隧道可见正文/元数据（方案 B） |
| 平台侧无法登记 URL | 三个平台后台的 Webhook 配置权限与可填写 URL 的管理权限（不需要把密码交给 emo） |
| 真实联调 | 测试账号、测试小程序/应用、沙箱开关；不得用真实用户私信做首次验证 |
| 证书 | 域名所有权与 ACME 443/80 可达；证书私钥只存在主人基础设施 |

相关：[进程模型](../adr/0001-process-model.md)、[不持久化消息](../adr/0002-no-message-storage.md)、[安全边界](../security.md)、[渠道索引](README.md)。
