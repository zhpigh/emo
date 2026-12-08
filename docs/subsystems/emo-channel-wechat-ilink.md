# emo-channel-wechat-ilink

`wechat` / `微信` 的第一版真实收发路径是腾讯维护的 **iLink/ClawBot** 官方
HTTPS JSON API，不是桌面自动化。daemon 是唯一持有连接的进程；本适配器只在
`Channel::connect`（daemon 已取得 home lock 后）启动 `getUpdates` 长轮询，出站
使用一次 `sendMessage`。

## 官方边界

实现对齐 Tencent `openclaw-weixin` beta 协议（接口和字段可能变化）：

- `POST https://ilinkai.weixin.qq.com/ilink/bot/getupdates`
- `POST https://ilinkai.weixin.qq.com/ilink/bot/sendmessage`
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
AX、注入、hook、OCR、缓存提取、非官方个人号协议或公开 relay。第一切片通过
`EMO_WECHAT_ILINK_TOKEN` 接收用户在授权后交给本进程的 bot token，并同时要求
`EMO_WECHAT_ILINK_USER_ID`；token、context token 和会话元数据只在进程内存中存在。
不会写入 store、文件、日志或 argv。会话 TTL 到期、官方返回授权撤销（包括 `-14`）、
或发送鉴权失败时，连接停止且 token 缓冲区 zeroize；不会自动刷新或猜测授权。

## 配置

```sh
export EMO_WECHAT_ILINK=1
export EMO_WECHAT_ILINK_TOKEN='owner-supplied-token'
export EMO_WECHAT_ILINK_USER_ID='owner-supplied-ilink-user-id'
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
事件拒绝、去重和 approval 的 exact binding/过期/重放边界；它们不是微信真实收发
证据。真实账号 A/B 验证仍待执行：至少需要两个用户、扫码授权、真实 direct 入站、
带 context token 的确认后出站、撤销/过期和停机检查。beta 接口变更、账号资格、
地区/灰度、速率限制和真实 delivery 语义仍是显式风险。

桌面 AX crate 仅保留历史兼容测试，不再是 daemon `wechat` 收发 provider；任何
AX detection-only 结果都不能宣称官方 iLink 收发完成。
