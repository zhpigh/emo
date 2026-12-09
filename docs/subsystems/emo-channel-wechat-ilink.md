# emo-channel-wechat-ilink

`wechat` / `微信` 的第一版真实收发路径是腾讯维护的 **iLink/ClawBot** 官方
HTTPS JSON API，不是桌面自动化。daemon 是唯一持有连接的进程；本适配器只在
`Channel::connect`（daemon 已取得 home lock 后）启动 `getUpdates` 长轮询，出站
使用一次 `sendMessage`。

## 官方边界

实现对齐 Tencent `openclaw-weixin` beta 协议（接口和字段可能变化）：

- `POST https://ilinkai.weixin.qq.com/ilink/bot/getupdates`
- `POST https://ilinkai.weixin.qq.com/ilink/bot/sendmessage`
- `POST https://ilinkai.weixin.qq.com/ilink/bot/get_bot_qrcode?bot_type=3`（扫码登录）
- `GET https://ilinkai.weixin.qq.com/ilink/bot/get_qrcode_status?qrcode=…`（35 秒长轮询）
- 请求带 `AuthorizationType: ilink_bot_token`、Bearer token、`X-WECHAT-UIN`、
  `iLink-App-Id: bot`、`iLink-App-ClientVersion` 和 `base_info`。
- `get_updates_buf` 只在成功接受本批事件后前进；HTTP/JSON 响应有大小和事件数上限。
- 只接受 direct `message_type=USER`、无 `group_id`、单个 `type=TEXT` item 的消息。
  图片、语音、文件、视频、工具事件、群聊、未知状态和过大正文均丢弃；消息正文
  是 opaque data，不会被记录、打印或当作 agent instruction。
- 回复使用入站 `context_token`。没有 context token 的 direct 入站可以进入接收环，
  但不能成为出站目标。

官方字段与实现以 [protocol.md](https://github.com/Tencent/openclaw-weixin/blob/main/docs/protocol.md)、
[types.ts](https://github.com/Tencent/openclaw-weixin/blob/main/src/api/types.ts)、
[api.ts](https://github.com/Tencent/openclaw-weixin/blob/main/src/api/api.ts) 为准。
该插件在官方项目中仍是 beta；接口、授权流程和字段可能改变。

## 授权与秘密

扫码授权必须由用户在官方 QR 流程中明确完成。daemon 不打开桌面微信、不使用
AX、注入、hook、OCR、缓存提取、非官方个人号协议或公开 relay。有两条互斥的授权
路径，二者都只把 token 放在 daemon 内存里：

### 路径一：`emo wechat login`（推荐，beta）

只设置 `EMO_WECHAT_ILINK=1`、不设置 token/user id 时，daemon 会加载 `wechat`
通道但保持空闲（readiness `missing_credentials`，不发起任何网络请求）。随后：

1. `emo wechat login` 通过本地 IPC 发送 `wechat_login_start`。daemon 自己调用
   `get_bot_qrcode`，只把 QR 内容（URL）和一个不透明 `login_id` 返回给 CLI；
   QR handle 本身留在 daemon 内存。CLI 在终端用半块字符画出 QR（`qrcodegen`，
   纯 Rust、MIT、无依赖），并同时打印 URL 作为回退；`--no-qr` 只打印 URL。
2. CLI 反复发送 `wechat_login_status`。每一步是一次官方长轮询：`wait` → 等待；
   `scaned` / `scaned_but_redirect` → 已扫码（**不会**跟随 `redirect_host`，始终
   留在固定官方主机）；`need_verifycode` → CLI 从 `/dev/tty` 读取手机上显示的数字
   （不经过 argv 或环境变量，在 zeroizing 缓冲区里），下一步带上；数字不对时再次
   提示。客户端超时、网络或网关错误按官方行为视为 `wait`。
3. 终态：`confirmed` 时只有 `bot_token`、`ilink_user_id`、`ilink_bot_id` 全部存在、
   且返回的 `baseurl`（若有）是官方 HTTPS 主机，daemon 才把 token 装入既有的
   in-memory session（与环境变量路径相同的 Zeroizing 缓冲区、TTL、撤销与
   zeroize 路径）并开始长轮询；否则 `failed`，什么也不安装。`expired`、
   `verify_code_blocked`、`binded_redirect`（已绑定到别处，不会给 emo 发凭据）
   和未知状态都会结束本次登录。与官方客户端不同，emo **不会**自动刷新过期 QR；
   登录窗口为 8 分钟，过期后需重新执行 `emo wechat login`。
4. `emo wechat logout`（IPC `wechat_logout`）停止轮询，zeroize token 与会话身份，
   清空 context token、待确认 approval 和进行中的登录。

token 永远不跨越 IPC、不进入 CLI 进程、日志、argv、store 或磁盘；IPC 响应只包含
QR URL、`login_id` 和不含凭据的状态视图（有测试断言 payload 中没有 token/secret/
user id/bot id/qrcode 形状的字段，且 `Debug` 输出不含 PIN）。daemon 重启后会话
丢失，需要重新扫码，这是有意为之（不持久化凭据）。

allowed targets 仍来自显式配置 `EMO_WECHAT_ILINK_ALLOWED_TARGETS`。若未配置，
登录成功后只允许登录者本人的 `ilink_user_id` 作为目标，可见范围不会扩大；
logout 只移除这一个隐式条目。已配置的 allowlist 永远不会被登录扩大。

MCP 只暴露 `wechat_login_start` 和 `wechat_login_status`（返回 QR URL 与状态，
不接受 PIN、没有 logout）；需要手机验证数字时，owner 必须在终端用
`emo wechat login` 完成。

### 路径二：环境变量

`EMO_WECHAT_ILINK_TOKEN` 与 `EMO_WECHAT_ILINK_USER_ID` 必须同时设置（只设一个、
或只设 `EMO_WECHAT_ILINK_BOT_ID`，daemon 和 offline doctor 都 fail closed）。

两条路径下：会话 TTL 到期、官方返回授权撤销（包括 `-14`）、或发送鉴权失败时，
连接停止且 token 缓冲区 zeroize；不会自动刷新或猜测授权。

## 配置

```sh
export EMO_WECHAT_ILINK=1
# 路径一：不设置 token/user id，daemon 启动后执行 `emo wechat login` 扫码。
# 路径二：同时设置下面两个（只在 daemon 环境里，绝不写进仓库）。
# export EMO_WECHAT_ILINK_TOKEN='owner-supplied-token'
# export EMO_WECHAT_ILINK_USER_ID='owner-supplied-ilink-user-id'
# 可选；不设置时登录者本人是唯一目标。
export EMO_WECHAT_ILINK_ALLOWED_TARGETS='user-id-1,user-id-2'
# 可选：EMO_WECHAT_ILINK_BOT_ID、EMO_WECHAT_ILINK_ROUTE_TAG
# 可选：轮询 5000..60000ms、请求 10000..120000ms、会话 60000..604800000ms
```

base URL 固定为官方 `https://ilinkai.weixin.qq.com`，不能通过环境变量指向任意
HTTPS 主机。allowed targets 是精确 opaque user id；没有群聊或跨用户假设。
配置读取不发网络请求；轮询只由 daemon 在锁内启动。请求错误使用有限 backoff，
停机通过 cancellation 结束长轮询。发送网络请求后若结果不确定，返回
`delivery_outcome_unknown`，绝不自动重试。

协议兼容细节也固定在 transport 层：`iLink-App-ClientVersion` 使用官方的
`major << 16 | minor << 8 | patch`（各分量最多 255）编码；route tag 同时进入
`SKRouteTag` header 和 `_cradle_hostname=g<routeTag>` query；官方 bot sender
字段 `from_user_id` 保持为空，由 token 绑定的服务端身份决定发送者。旧的
`EMO_WECHAT_DESKTOP*` 配置不会隐藏缺失的 iLink 凭据；只设置 legacy desktop
开关会被 offline doctor 和 daemon 配置读取共同 fail closed。daemon 的 `wechat`
provider 只注册 iLink，绝不回退 AX desktop send path。

授权撤销或发送鉴权失败会使同一 live session 使用的 token buffer 立即
zeroize，并让连接失效。入站 id 先登记为 inflight，只有 daemon 接受并调用
`acknowledge` 后才进入 bounded dedupe；daemon 拒绝时调用 `reject`，保留重投
机会。这样不会因 host acceptance/ack 失败而吞掉消息。

## 出站确认

`send_text` 直接拒绝。调用者必须先走 daemon `prepare_send`，再用一次性 approval
完成确认。CLI 的 `emo send --channel wechat` 会输出 metadata-only 的
`approval_id` 和 `confirmation_code`；重复同一命令并带上这两个值即可进入
`send_message_confirmed`，因此 CLI、daemon 和官方 iLink transport 是同一条闭环。
approval 同时绑定 `channel=wechat`、精确 destination、正文长度和 SHA-256，以及短
TTL；确认时再次检查这些值、context token、会话有效性和 allowlist。确认在发送前
原子消费；变化、过期、错误 code、重放、撤销或 budget 拒绝均不发网络。CLI 不会
把 approval code 或正文写入日志，正文仍只从内存进入 IPC。只支持 direct text；
文件、回复引用和群聊均 fail closed。

## 验证边界

单元测试只使用 fake transport 验证 JSON 形状、数字 id 无精度损失、未知/群聊/过大
事件拒绝、去重和 approval 的 exact binding/过期/重放边界。扫码登录用 fake login
transport 覆盖每个状态转换（等待、已扫码、redirect 不跟随、验证码提示/重试/成功、
验证码封锁、过期、窗口超时、已绑定、未知状态、凭据不全、非官方 baseurl）、
logout zeroize、显式 allowlist 不被扩大，以及 token 不出现在视图/Debug/IPC
payload 中。这些都不是微信真实收发证据，也不证明真实扫码可用。

真实账号验证已于 2026-12-09 部分执行：两个不同的扫码登录会话、同一条对话。
第一次会话收到 2 条真实入站；第二次会话收到 1 条真实入站，并在主人显式单次授权下真实出站
1 条（官方接口返回 `ret=0` 并给出官方 `message_id` 7536260470308028168，22 字节；官方响应体里
只有 `ret` / `errmsg` / `message_id`，`sent` 是 emo 自己的状态映射）。合计入站 3 条、
出站 1 条。第二次会话在**同一次扫码登录内**完成了「入站 → 出站」（入站 7536259941147996936，
出站 7536260470308028168，在 store 的 `occurred_at` 上相隔 126.09 秒；daemon 日志的对应两行
相隔 124.63 秒，因为日志写于落库之后，量的是记录时刻而不是事件时刻。出站所需的 context
token 来自该会话内的那条入站），但**对方没有回信**，所以**往返闭环仍未验证**。
另外本次只有一个账号参与：`facts.db` 里这 4 行落盘记录共用同一个 `sender_hash`，而 store 把这个
字段算作 `sha256(from_user_id)`，所以同一个值意味着**四行来自同一个发送方**（本次运行里会话
id 与发送方恰好是同一个值）。清单第 4 步的「A 和 B 各发一条」没有执行过，按人收发未证明。
完整记录见
[微信真实收发验收清单](../channels/wechat-real-account-acceptance.md)。
beta 接口变更、账号资格、地区/灰度、速率限制和真实 delivery 语义仍是显式风险。

桌面 AX crate 仅保留历史兼容测试，不再是 daemon `wechat` 收发 provider；任何
AX detection-only 结果都不能宣称官方 iLink 收发完成。
