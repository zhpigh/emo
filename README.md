# emo

emo 是一个开源的本机 Harness 消息桥：一次安装，让 Claude Code、Codex、其他 Harness 和终端都能通过同一套本地服务收发渠道消息。

**Stage 1 验收范围**是主人批准的六个社交渠道——微信 WeChat（`wechat`，官方腾讯
iLink/ClawBot opt-in beta）、钉钉 DingTalk（`dingtalk`）、飞书 Feishu（`feishu`）、
Telegram、WhatsApp Cloud 与 Slack——加上同一套标准 CLI / MCP / Skill / 自定义脚本接入层
（见 [统一接入](docs/unified-access.md)）。仓库实现的渠道多于 Stage 1 所需（QQ、Discord、
企业微信、Google Chat、Matrix、Mastodon、Teams、Messenger、Viber、X、LINE、邮件等），
这些渠道均已实现并受支持，只是不在 Stage 1 验收范围内，**不是缺失或未实现的渠道**。
两处诚实的验证缺口仍然成立：微信 iLink 尚未完成真实双账号收发往返验证；WhatsApp 入站
需要用户自建公网 HTTPS gateway，尚未用真实 Meta 凭据验证。详见下文对应章节与
[渠道能力矩阵](docs/channel-capability-matrix.md)。

当前阶段实现 **飞书、钉钉、QQ 机器人、Discord Bot、企业微信智能机器人、Slack Socket Mode、Telegram Bot、Google Chat、Matrix、WhatsApp Cloud 出站文本、Mastodon、Microsoft Teams ACS Socket Mode（公开预览）、Messenger 官方发送 API 与 Viber 官方出站切片** 与基础架构；Weibo 和 Bilibili 当前仅有官方能力阻塞与 fail-closed 状态模型，不属于已实现渠道；
QQ 仅使用官方 QQ 机器人网关与 OpenAPI，Discord 仅使用官方 Bot Gateway 与 REST API，
Slack 仅使用官方应用与 bot token，Telegram 与 Google Chat 仅使用官方 API，WhatsApp Cloud 仅使用官方 Cloud API：出站保持精确 allowlist，入站只接受用户自建 HTTPS gateway 转发到 emo 私有 Unix socket 的签名文本事件；Mastodon 仅使用所有者选定实例的官方 API，Matrix 仅使用官方 Client-Server API，Microsoft Teams、Messenger 与 Viber 仅使用各自官方 API。
Messenger 仅实现官方 Page Send API 的显式文本回复；Viber 仅实现官方 Bot API 出站文本。WhatsApp Cloud 不由 emo 托管公网 listener、relay、tunnel、VPS 或云中继，实时入站的公网 TLS、Meta callback 与 WABA subscription 由用户自建入口负责。
企业微信是独立渠道 `wecom`（显示名“企业微信”），仅使用官方智能机器人长连接，渠道 id、配置、凭据、状态与发送目标均不与微信共用。
微信客服是独立渠道 `wechat-kf`（显示名“微信客服”），是**按人收发**的唯一官方路线：官方
WeCom 客服 API 的加密签名回调经用户自建 HTTPS gateway 转发到 emo 私有 Unix socket，再由
`kf/sync_msg` 拉取消息，`kf/send_msg` 发给指定客户；仅文本，客户以 HMAC 派生的
`opaque_<hex>` 人级引用寻址，原始 `external_userid` 只留在 daemon 内存。官方硬限制被
fail-closed 地编码：同一客户在其最后一次发言后 48 小时内最多 5 条消息，超出即拒绝。
每次出站都需要绑定渠道、目的地与正文的单次 owner 审批，MCP 只暴露 start/status。
**v0.2.0 未实现微信客服路径**；它需要企业主体（企业微信号、企业验证、绑定视频号、
后台开启 API、创建客服账号），且尚未用真实租户验证。
首批独立运行时插件为飞书、企业微信和 Codex Harness；其余适配器仍可独立构建和测试，但尚未包装为运行时插件，daemon 不会静默静态加载它们。

**邮件** 是统一渠道 `email`（显示名“邮件”）：Gmail、Outlook、个人邮箱、企业邮箱、
IMAP/SMTP 只是 daemon 内部账号配置，不拆分为多个顶层渠道。生产构造使用真实
rustls TLS IMAP/SMTP（993/465，证书与主机名校验，无明文回退），mock 仅用于测试。
收信使用 BODY.PEEK、25 秒 IDLE 与有界轮询，不设置 \Seen；UIDVALIDITY 变化会先
失效旧状态，最多四个 folder worker 并发并独立重连。发信分准备与投递两步：首次
`send_message` 只准备意图，daemon 返回随机、单次、短时效的 `email:draft:` 句柄；
再次以相同正文/文件和 `email {draft}` 调用，`conversation_id` 使用该 draft。
收件人 allowlist 只是目的地目录：所有 To/Cc/Bcc 都必须在列表中，空列表拒绝投递。
所有外部发送（包括纯正文和已 allowlist 的收件人）都必须逐次获得 owner 审批。
当前没有可信的人工来源 broker，生产审批 fail-closed 为 `human_approval_unavailable`，
不发送 SMTP 也不扣发送预算；TTY、输入字符串或 raw IPC 都不是人工审批证明。
未来接入点是独立的 owner-only challenge/broker，审批秘密不得经 Harness API 返回，
并绑定精确操作、草稿、账号、收件人、主题、正文哈希、附件、线程和单次时效。
草稿绑定账号、实际收件人、主题、线程父级、正文哈希与真实附件名称/哈希；公开
`email:msg:` 按账号、目录、UIDVALIDITY、UID 区分传输副本，不再让相同 Message-ID
的副本共享 ID。
身份歧义即拒绝；附件与
bcc 默认关闭，二进制文件仅以内存中的 base64 MIME 发送，不落盘。email 是纯网络通道，
不使用任何桌面自动化。尚无真实 provider 凭据或 live-provider 集成测试，TLS/SASL、
OAuth refresh、IDLE 与 Sent 目录副作用仍是部署待验证项。
另实现 **LINE 官方 Messaging API 的出站文本推送切片**：仅支持显式 push，
接收与 daemon 回复因公网 Webhook 入口仍被主人暂停而保持关闭；这不是完整
LINE 双向接入，也不代表平台权限或投递已经验证。详见
[LINE 子系统](docs/subsystems/emo-channel-line.md)。

另提供 **opt-in 微信官方 iLink/ClawBot beta 收发**（`wechat`，显示名“微信”）：
只走腾讯维护的 HTTPS JSON `getUpdates` 长轮询与 `sendMessage`，扫码授权必须由用户
明确完成；token/session 只在 daemon 内存中保存并在过期或撤销时 zeroize。第一切片只接收
direct text、只向精确 allowlist 目标发送 text，出站必须逐次 approval；不支持群聊、媒体、
AX、桌面自动化、注入、hook、OCR、缓存提取、公开 relay 或非官方个人号协议。官方插件
仍是 beta，接口变更、账号资格、地区灰度和真实投递语义需真实账号 A/B 验证；合成 fake
transport 不是真实收发证据。企业微信（`wecom`，显示名“企业微信”）是独立的官方收发渠道。
历史 AX crate 不再作为 daemon `wechat` provider。详见
[微信 iLink 子系统](docs/subsystems/emo-channel-wechat-ilink.md)。

## 承诺边界

**emo 客户端不持久化消息。**

- 消息正文只存在于 daemon 的有限内存环形缓冲和发给授权 Harness 的响应中。
- 落盘只保存任务事实：渠道、会话、消息 ID、发送者哈希、大小、状态和时间。
- 日志默认只有 ID、哈希、大小和状态，没有正文、密钥或完整事件。
- 消息和缓冲随 daemon 重启清空；任务事实保留。

这不等于平台本身不保存消息。飞书、钉钉、QQ、Discord、微信等平台的保留行为不受 emo 控制。

## 架构

```text
Claude Code / Codex / other Harness
             |
        emo-mcp (stdio)          emo CLI fallback
             \                    /
              \                  /
          Unix socket + per-start capability
                         |
                    emo-daemon
                    |        |
             memory ring   SQLite task facts only
                    |
   Feishu / DingTalk / QQ / Discord / WeCom / Slack WebSocket + HTTPS (outbound only)
   Email IMAP/SMTP (inbound + outbound)
   Telegram Bot API getUpdates long polling (outbound only)
   Google Chat REST polling / Matrix Client-Server sync / Mastodon API polling (outbound only)
   Microsoft Teams ACS + Azure SignalR / Connector REST (outbound only, public preview)
   LINE Messaging API explicit text push only (receive blocked)
   Google Chat API / Matrix Client-Server sync / Mastodon API polling (outbound only)
   WhatsApp Cloud API text sends and owner-gateway signed text inbound
   Messenger Page Send API text replies (outbound only; receive blocked)
   Viber Bot API send_message (outbound only; public webhook receive blocked)
   WeChat iLink/ClawBot HTTPS JSON direct text (opt-in beta; real-account A/B pending)
                plugin host
                    |
        independent plugin executables
          |        |          |
       Feishu    WeCom     Codex plan
       WSS/HTTPS WSS      declarative only

   Other channel adapters: host-native from the daemon environment; wrappers staged
     DingTalk / QQ / Discord / Slack WebSocket + HTTPS (outbound only)
     Telegram Bot API getUpdates long polling (outbound only)
     Google Chat REST polling / Matrix Client-Server sync / Mastodon API polling (outbound only)
     Messenger Page Send API text replies (outbound only; receive blocked)
     Viber Bot API send_message (outbound only; public webhook receive blocked)
     WeChat desktop AX (historical connector; not loaded by the daemon)
   Optional owner-approved Webhook ingress:
     platform -> user-owned gateway -> private Unix socket
```

只有一个 daemon 拥有渠道连接；渠道插件是 daemon 按需启动的独立进程。直接渠道保持
出站连接，WhatsApp 入站只走用户自建网关；Webhook 例外仅允许用户自己的网关把平台请求转发到私有 `0600` Unix socket
（位于 `0700` run 目录），不监听 TCP 或公网地址。emo 不提供公网监听、public relay、
云中继或托管回调服务，也不会在 daemon 接受请求前替平台报告成功。小红书适配器目前
只实现官方小程序客服 GET 握手验签；加密 POST、发送与附件保持关闭，且运行时注册等待
对应插件包装，不能把握手通过描述为生产客服消息已接通。详见
[小红书子系统](docs/subsystems/emo-channel-xiaohongshu.md)。插件机制、契约和默认配置见
[插件架构](docs/plugins/README.md)与 [ADR 0015](docs/adr/0015-plugin-process-architecture.md)。

## 构建与检查

需要 Rust 1.89+、`just` 和 `jq`（用于只读 worker 恢复脚本测试）。

```sh
cargo build --workspace
just check
```

`just check` 是唯一完成门槛：格式检查、clippy `-D warnings`、工作区全部 feature 测试、存储/Webhook/小红书/LINE/Viber 架构测试、文档索引与链接检查、开发速度采集器测试、静态隔离 `audit-guard`、只读 worker 恢复脚本测试。所有测试都不需要真实飞书、钉钉、QQ、Discord、企业微信、Slack、Telegram、Google Chat、LINE、Matrix、Mastodon、Messenger、Viber、小红书、Webhook、WhatsApp Cloud 或邮件 provider 凭据或外部网络；Webhook 测试只使用合成请求和本机私有 Unix socket，LINE 只使用 fake transport 与同机 loopback mock，邮件自动化测试使用 mock transport 与本地 loopback TLS。GitHub Actions 复用同一门禁并额外执行 `cargo build --workspace`，另用 Rust 1.89 构建工作区并运行企业微信测试，防止最低版本兼容性回归。开发过程改进循环、指标与复核清单见 [Development RSI](docs/engineering/development-rsi.md)。

## 安装到本机

从源码检出后用一条命令完成构建、Harness 注册与 daemon 启动：

```sh
just install
```

它等价于构建 release 后运行 `emo setup`：

```sh
cargo build --release --workspace
./target/release/emo setup
```

`emo setup` 会检查 `emo-mcp`、`emo-daemon` 与 `EMO_HOME`，启动唯一的常驻
daemon，确认 task-fact store 已初始化并验证 MCP `initialize` / `tools/list`，按 `emo harness list` 检测本机适配器，再以事务方式写入 MCP 配置（仅 Claude Code 和 Codex 另装精简 skill）；任何
daemon/MCP 失败都会非零退出且不写 Harness 配置。它支持 `CLAUDE_CONFIG_DIR`
与 `CODEX_HOME`，保留 symlink，并为无法自动化的部分打印确切的手工步骤。它是
幂等的；先用 `emo setup --dry-run` 预览（此时 `EMO_HOME` 标为未验证）。未知
Harness 不会写入猜测配置，而是只打印手工 MCP stdio 配方与 CLI 用法。支持的
Harness、版本、手工回退和卸载步骤见
[安装与 Harness 接入](docs/install.md)。

## 插件安装

插件是独立可执行文件，不是 daemon 内的动态库。构建本地插件包并安装：

```sh
just plugin-packages                      # 输出到 target/plugin-packages
emo plugin install ./target/plugin-packages/feishu
emo plugin install ./target/plugin-packages/wecom
emo plugin install ./target/plugin-packages/codex
emo-daemon stop
emo plugin enable feishu                # 按需启用；默认发送仍关闭
emo plugin enable codex
emo setup
```

`just plugin-packages` 在 `target/plugin-packages` 已存在时会拒绝覆盖（避免替换已复核安装的包）；
重新打包用 `just plugin-packages-rebuild`，它只重建「除插件包外不含其它内容」的目录，
遇到别的内容一律拒绝并保持原样。

`emo plugin list/info/install/remove/enable/disable` 只接受显式本地包。安装后默认禁用；
启用、禁用和卸载都要求先停止 daemon，完成后再启动 daemon。默认配置文件
[`plugins/default-profile.json`](plugins/default-profile.json)推荐 Codex、飞书和企业微信三个插件，
其中渠道插件在设置凭据并审查 manifest 前保持禁用。发送必须显式设置 `EMO_ALLOW_SEND=1`，
建议同时设置 `EMO_ALLOWED_CHANNELS` 与 `EMO_ALLOWED_CONVERSATIONS`。附件能力在 v1 中关闭。

个人微信 `wechat` 默认关闭；daemon 仅在显式设置 `EMO_WECHAT_ILINK=1` 时加载官方 iLink。
授权有两条路径：`emo wechat login` 让 daemon 自己取官方 QR 并长轮询扫码结果，bot token
只装进 daemon 内存、从不跨 IPC；或者在 daemon 环境里同时设置
`EMO_WECHAT_ILINK_TOKEN` 与 `EMO_WECHAT_ILINK_USER_ID`。未配置
`EMO_WECHAT_ILINK_ALLOWED_TARGETS` 时，登录者本人是唯一目标，登录不会扩大可见范围；
已配置的 allowlist 也不会被登录扩大。direct text 之外的事件、群聊和媒体均 fail closed，
出站走 `prepare_send` + 单次 approval。token、context token 和正文不落盘、不进日志或 argv；
停机、过期、撤销和未知 delivery 均不自动重试。扫码登录本身是 beta，真实账号的
双账号收发验证仍待执行，详见
[微信 iLink 子系统](docs/subsystems/emo-channel-wechat-ilink.md)。企业微信 `wecom`
仍通过其独立官方插件收发。

Microsoft Teams（`teams`）仅支持官方 ACS Socket Mode 公开预览：需要符合条件的新机器人和
管理员授权，单区域收发纯文本，不启用附件，也不要求公网回调。真实租户的收发尚未验证；
配置、限制和管理员验收步骤见 [Teams 子系统文档](docs/subsystems/emo-channel-teams.md)。

`EMO_HOME` 默认是本机数据目录下的 `emo`（macOS 通常为 `~/Library/Application Support/emo`，Linux 通常为 `~/.local/share/emo`）。run 目录、socket 和 capability 文件分别使用 `0700`、`0600` 权限；每次 daemon 启动都会轮换 capability。

## 飞书配置

先安装并启用 `feishu` 插件，再在启动 daemon 的进程中设置环境变量，不要写入仓库：

```sh
export EMO_FEISHU_APP_ID='cli_...'
export EMO_FEISHU_APP_SECRET='...'
export EMO_FEISHU_BOT_OPEN_ID='ou_...'   # 推荐
emo-daemon run
```

管理员还需要创建并发布企业自建应用、启用长连接事件订阅、订阅
`im.message.receive_v1`、批准最小权限，并把机器人加入需要接收 @ 消息的群。
完整权限清单与故障排查见
[飞书子系统文档](docs/subsystems/emo-channel-feishu.md#owner-supplied-requirements)。

## 钉钉配置

钉钉适配器使用官方 Stream 模式长连接，发送使用机器人 OpenAPI，同样只需要出站连接。
首批插件尚未包装钉钉；下列环境变量供适配器测试和后续插件使用，daemon 当前不会自动加载它：

```sh
export EMO_DINGTALK_CLIENT_ID='ding...'
export EMO_DINGTALK_CLIENT_SECRET='...'
export EMO_DINGTALK_ROBOT_CODE='ding...'   # 可选，默认等于 client id
emo-daemon run
```

管理员还需要创建带机器人的企业内部应用、启用 Stream 模式、订阅机器人消息回调，
并授予接收/发送机器人消息及上传下载机器人消息文件的权限。完整清单与当前限制见
[钉钉子系统文档](docs/subsystems/emo-channel-dingtalk.md#owner-supplied-requirements)。
仓库内尚未使用真实租户凭据做端到端验证。

## QQ 配置

QQ 适配器接收使用官方 QQ 机器人 WebSocket 网关，发送使用官方 OpenAPI v2，同样只需要
出站连接，不使用 webhook、公网地址或个人号协议：

```sh
export EMO_QQ_APP_ID='...'
export EMO_QQ_CLIENT_SECRET='...'
# 可选；默认值见子系统文档
# export EMO_QQ_API_BASE='https://api.sgroup.qq.com'
# export EMO_QQ_TOKEN_URL='https://bots.qq.com/app/getAppAccessToken'
emo-daemon run
```

管理员还需要在 QQ 开放平台创建并发布机器人、启用群与 C2C 消息事件、把机器人加入
需要接收消息的群，并在群内 @ 机器人。QQ 单聊发送使用 `user:<user_openid>`，群发送
使用 `group:<group_openid>`。当前官方整文件上传上限为 5 MiB；更大的文件需要平台
的 URL/分片上传，emo 不增加公网中继，因此会明确拒绝。完整权限清单、API 基址差异
与当前限制见
[QQ 子系统文档](docs/subsystems/emo-channel-qq.md#owner-supplied-requirements)。
仓库内尚未使用真实 QQ 租户凭据做端到端验证。首批插件尚未包装 QQ；daemon 当前不会自动加载它。

## Discord 配置

Discord 接收使用官方 Bot Gateway WebSocket，发送使用官方 REST API，仅建立出站
连接；不使用个人号、webhook、公网中继或桌面自动化：

```sh
export EMO_DISCORD_BOT_TOKEN='...'
# 可选；默认 true，需在 Discord Developer Portal 启用 Message Content Intent
export EMO_DISCORD_MESSAGE_CONTENT='true'
emo-daemon run
```

管理员需要在官方 Developer Portal 创建应用和 Bot、启用 Message Content Intent、
用最小权限邀请机器人加入测试服务器，并确认目标频道允许 View Channels / Send
Messages。群文本频道和私聊均使用 `channel:<channel_id>` 发送目标；裸 id 会被拒绝。
当前仅支持文本收发，不支持文件、媒体下载或历史读取。未配置 token 时不会启用
Discord；配置解析不进行网络请求，只有 daemon 持锁后才连接。
完整权限、心跳恢复、隐私约束与未验证项见
[Discord 子系统文档](docs/subsystems/emo-channel-discord.md#owner-supplied-requirements)。
仓库内尚未使用真实 Discord Bot 凭据做端到端验证。

## 企业微信配置

先安装并启用 `wecom` 插件。企业微信接收使用官方**智能机器人长连接**，发送也走同一条出站 WebSocket，不使用
webhook、公网地址、回调 URL 或微信个人号非官方协议。这是企业微信机器人，不是微信
桌面连接器（后者是另一条独立渠道）：

```sh
export EMO_WECOM_BOT_ID='...'
export EMO_WECOM_BOT_SECRET='...'
# 可选；默认 wss://openws.work.weixin.qq.com；仅允许官方 WSS 主机
# export EMO_WECOM_WS_URL='wss://openws.work.weixin.qq.com'
emo-daemon run
```

管理员需要在企业微信管理后台创建智能机器人、启用「API 模式 → 长连接」，并复制
`BotID` 与长连接 `Secret`（不是回调模式的 `Token`/`EncodingAESKey`）。企业微信单聊
发送使用 `user:<userid>`，群发送使用 `group:<chatid>`。当前实现只发送 markdown
文本；文件发送、媒体下载解密、流式回复和模板卡片尚未实现。平台上每个机器人只有
一条有效长连接，这也与 emo 的单一 daemon 模型一致。完整权限清单、配额与未验证项见
[企业微信子系统文档](docs/subsystems/emo-channel-wecom.md#owner-supplied-requirements)。
仓库内尚未使用真实企业微信租户凭据做端到端验证。

## Slack 配置

Slack 接收使用官方 Socket Mode AppsNet WebSocket，发送使用 bot token 调用
`chat.postMessage`，只需要出站 HTTPS/WSS，不使用 webhook、公网地址或个人账号历史：

```sh
export EMO_SLACK_APP_TOKEN='xapp-...'
export EMO_SLACK_BOT_TOKEN='xoxb-...'
emo-daemon run
```

管理员需要创建 Slack app、启用 Socket Mode、授予 `connections:write` 与
`chat:write`、配置消息事件订阅并邀请 bot 加入目标频道。频道发送使用
`channel:<channel_id>`，私聊使用入站事件中的应用私聊 id `dm:<app_dm_id>`；支持文本与线程回复，不支持文件
发送和媒体下载。完整清单与未验证项见
[Slack 子系统文档](docs/subsystems/emo-channel-slack.md#owner-supplied-requirements)。
仓库内尚未使用真实 Slack workspace 凭据做端到端验证。

## Telegram 配置

Telegram 只使用官方 Bot API 的 `getUpdates` 出站长轮询和 `sendMessage`，不使用
webhook、公网回调、个人账号历史或非官方客户端协议：

```sh
export EMO_TELEGRAM_BOT_TOKEN='...'
emo-daemon run
```

发送目标使用 `chat:<numeric_chat_id>`，回复引用使用
`chat:<numeric_chat_id>:<message_id>`；forum topic 使用
`chat:<numeric_chat_id>:topic:<topic_id>`，回复引用再加上 `:<message_id>`，
发送时传递 `message_thread_id`，不同 topic 不会合并为同一会话。配置阶段不连接网络；
只有 daemon 取得独占锁后才开始轮询。当前仅支持文本，消息正文只驻留内存，含 token
的 URL 和错误响应不会写入日志。真实账号行为仍需 Bot 所有者验证，见
[Telegram 子系统文档](docs/subsystems/emo-channel-telegram.md#owner-supplied-requirements)。

没有飞书、钉钉、QQ、Discord、企业微信、Slack、Telegram、Google Chat、Matrix、Mastodon、Messenger、Viber 或邮件凭据也可以运行 `emo doctor` 和所有测试；此时 daemon 显示 `channels: none configured`。
## LINE 出站配置（接收关闭）

LINE 使用官方 Messaging API，但只实现显式文本 push。接收需要公网 HTTPS
Webhook，而当前公网 ingress 与云中继仍被暂停；`emo recv` 不会收到 LINE 消息，
daemon 也拒绝 LINE `reply_to`，不会猜测、缓存或重放 reply token：

```sh
export EMO_LINE_CHANNEL_ACCESS_TOKEN='...'
# 可选：仅在未来获准的 inbound Webhook 签名验证路径中需要
export EMO_LINE_CHANNEL_SECRET='...'
# 仅主人审批终端与 daemon 环境持有；至少 32 字节，不能交给 agent/MCP
export EMO_LINE_SEND_CONFIRMATION_KEY='...'
export EMO_ALLOW_SEND=1
export EMO_ALLOWED_CHANNELS=line
export EMO_ALLOWED_CONVERSATIONS='user:UExample,group:CExample,room:RExample'
emo-daemon run
```

每条 LINE 发送还必须经过 daemon 强制执行的主人确认：MCP、脚本和非交互
调用只能准备一条精确待发送操作，不能执行；直接 IPC `send_message(channel=line)`
会被拒绝。主人在带 `EMO_LINE_SEND_CONFIRMATION_KEY` 的交互终端运行
`emo approve-line-send <operation_id>`，核对完整目标与正文后批准。确认绑定
渠道、目标、完整正文和操作 id，默认 5 分钟过期，单次执行且不可重放；批准前
不扣预算、不调用 adapter。待发送正文、proof 与 key 仅驻留内存，不写日志或磁盘。
若 LINE 已明确接受消息、随后 sent fact 写入失败，daemon 返回独立的
`sent_but_recording_failed` 及权威发送引用；这不是拒绝，也不得自动重试或重新审批。
提交后的超时、响应体/成功响应解析失败、非 200 的歧义状态（含 5xx），以及
畸形、id 错配或意外的确认 IPC 响应均返回 `delivery_outcome_unknown`，不写
sent/failed fact，也不得自动重试或重新审批。可见预览会转义完整 bidi 控制集，
包括已弃用的 U+206A–U+206F。

目标必须分别使用 `user:U...`、`group:C...`、`room:R...`，裸 id 或错配前缀会被
拒绝。LINE 是发送策略的显式授权例外：即使通用 allowlist 为空表示不限制，LINE
仍必须同时精确列出 `line` 和目标 destination；仅有凭据或 channel allowlist 不会
放行发送。附件、文件发送和下载未实现。完整前置条件、阻塞原因与剩余风险见
[LINE 子系统文档](docs/subsystems/emo-channel-line.md)。

没有飞书、钉钉、QQ、Discord、企业微信、Telegram、Google Chat、Matrix、Mastodon、Messenger、Viber、Slack 或 LINE 凭据也可以运行 `emo doctor` 和所有测试；此时 daemon 显示 `channels: none configured`。

## WhatsApp Cloud 配置

WhatsApp Cloud 使用官方 Cloud API 显式授权文本发送，并支持通过用户自建 HTTPS gateway 转发到 emo 私有 Unix socket 的实时签名文本入站。`emo` 不托管公网 listener、relay、tunnel、VPS 或云中继；用户入口负责 Meta challenge、原始 body 验签与 ACK，emo 负责再次验签、严格解析、五分钟重放窗口、有界内存队列与去重。离线测试不等于真实 Meta 账号或公网回调已验证：

```sh
export EMO_WHATSAPP_ACCESS_TOKEN='...'
export EMO_WHATSAPP_PHONE_NUMBER_ID='...'
export EMO_WHATSAPP_ALLOWED_RECIPIENTS='phone:8613812345678'
export EMO_WHATSAPP_SEND_AUTHORIZED=true
export EMO_WHATSAPP_VERIFY_TOKEN='owner-chosen-meta-challenge-token'
export EMO_WHATSAPP_APP_SECRET='meta-app-secret' # only in the daemon environment
export EMO_WEBHOOK_GATEWAY_TOKEN='random-local-gateway-token'
export EMO_WEBHOOK_CONNECTIONS_JSON='[{"connection_id":"wa-main","channel":"whatsapp","enabled":true,"subject_type":"business_account","application_type":"cloud_api","ingress":{"configured":true},"capabilities":{"verified":true,"challenge":true,"inbound_event":true},"signing_secret_env":"EMO_WHATSAPP_APP_SECRET","platform_identity":"106540352242922"}]'
# 可选；默认 v27.0
# export EMO_WHATSAPP_GRAPH_VERSION='v27.0'
emo-daemon run
```

主人配置的允许接收者列表使用 `phone:<8-15 decimal digits>`，例如 `phone:8613812345678`，并且必须
精确匹配 1–128 个非空、无重复、最多 8192 字节的列表之一；但 AI 侧寻址用的是从入站消息学到的
作用域化不透明联系人引用，从不出现电话号码。每次发送都需要一次显式的单次批准，绑定规范化目标与
正文哈希；适配器会在网络传输前同时检查允许列表和显式发送授权。只有响应中恰好一个 `messages[]` 对象含有效 id、官方
`messaging_product` 与接收者元数据不矛盾时才记录为已发送；嵌套 `message_status` 是可选字段，
缺失或显式 `accepted` 均表示 API 接受，显式 `failed` 表示未接受。挂起、暂停、null、非字符串、
未知值、意外的顶层 `message_status` 或其他矛盾结果不会记录为已发送；接受状态未知或歧义时
不会自动重试。确认的限流信号仅包括 HTTP 429 和文档化错误码 80008；未确认的数字错误码不作限流
判断。文件、下载、回复引用和消息模板均未实现；
免费文本发送还受 Meta 的收件人 opt-in 与 24 小时客服窗口约束。完整 WABA、号码注册、令牌权限、
公网 HTTPS 回调、验签、订阅、重试与去重前提见
[WhatsApp Cloud 子系统文档](docs/subsystems/emo-channel-whatsapp.md)，整体能力状态见
[渠道能力矩阵](docs/channel-capability-matrix.md)。仓库内尚未使用真实 WhatsApp 凭据做
端到端验证。
首批运行时渠道插件为飞书和企业微信；钉钉、QQ、Discord、Slack、Telegram、Google Chat、Matrix、Mastodon、Messenger、Viber、微信和小红书的运行时插件包装属于后续工作；其余适配器尚未包装为运行时插件，daemon 不会静默静态加载它们。此处「已实现」指适配器存在且受支持：上述渠道除小红书外当前仍以 host-native 形式加载，运行时插件包装待后续完成；小红书只实现官方 GET 回调挑战切片，仍属 fail-closed 状态，不在已实现渠道内。

## Matrix 配置

Matrix 只使用官方 Client-Server API：通过环境变量提供 access token 和经校验的 HTTPS
homeserver，daemon 取得独占锁后发起带接收房间过滤器的有界 `/sync` 出站长轮询，并在本地进行
防御性房间过滤。游标与去重集合仅存在内存中，重启后的首次 sync 没有 `since`，近期事件可能重放，
因此是至少一次而非精确一次语义，也不承诺补齐离线 backlog。遇到 `timeline.limited` 会停止而
不跳过缺口，因为本切片未实现 backfill。

```sh
export EMO_MATRIX_ACCESS_TOKEN='...'
export EMO_MATRIX_HOMESERVER='https://matrix.example.org'
export EMO_MATRIX_ROOMS='!room:example.org'
emo-daemon run
```

发送默认关闭。需要发送时显式设置 `EMO_MATRIX_SEND_ENABLED=true`，并在
`EMO_MATRIX_SEND_ROOMS` 中列出已包含于 `EMO_MATRIX_ROOMS` 的允许房间。发送目标是带前导 `!`
的原始 room id。文件、附件下载与回复格式不支持，正文和凭据只驻留内存。真实 homeserver
兼容性和账号授权尚未验证，见
[Matrix 子系统文档](docs/subsystems/emo-channel-matrix.md#owner-supplied-requirements)。

## Viber 配置

Viber 当前只实现官方 Bot API 的出站文本切片，入站仍被阻塞：Viber 通常需要公网
HTTPS webhook，而 emo 的公网 ingress 与云中继保持暂停。此切片不监听公网端口、不调用
`set_webhook`，也不声称可以收消息：

```sh
export EMO_VIBER_BOT_TOKEN='...'
export EMO_VIBER_SENDER_NAME='emo'
export EMO_VIBER_ALLOWED_RECEIVERS='<subscribed_viber_user_id>'
emo-daemon run
```

三个变量都必须设置；接收者列表只接受 1–64 个精确的已订阅 Viber user id，不支持
通配符、广播、群、回复或附件。发送目标使用 `user:<viber_user_id>`，只有 daemon 持锁后
的 `get_account_info` readiness 成功才允许发送。所有者还必须拥有有效 Viber 账号和活跃
bot（Viber 文档称 bot 目前只能按商业条款创建），并记录订阅者 id；完整 webhook、CA、
事件与签名前置条件见 [Viber 子系统文档](docs/subsystems/emo-channel-viber.md#owner-supplied-requirements)。
真实账号授权与投递仍未验证，完整 Viber 条目在所有者批准入站路径前不算完成。

## 微博官方接入阻塞状态

`emo-channel-weibo` 目前只是离线配置/就绪度切片，不是 `Channel` 适配器，也未注册到
daemon 或已实现渠道列表。微博旧版公开私信发送接口已被官方标记为停止开放，当前官方
资料没有核验到可用的有界私信轮询接收契约，因此发送、接收和附件全部保持关闭；不使用
公网监听、云中继、爬取、个人号自动化或桌面模拟。完整证据、环境变量名称和解除阻塞条件见
[微博子系统文档](docs/subsystems/emo-channel-weibo.md)。在官方收发契约与主人认可的入站
路径成立前，微博整体事项仍未完成。

没有飞书、钉钉、QQ、Discord、企业微信、Slack、Telegram、Google Chat、Matrix、Mastodon、Messenger、Viber、WhatsApp Cloud 或 X 凭据也可以运行 `emo doctor` 和所有测试；此时 daemon
显示 `channels: none configured`。
没有飞书、钉钉、QQ、Discord、企业微信、Slack、Telegram、Google Chat、Bilibili、微博、LINE、Matrix、Mastodon、Messenger、WhatsApp Cloud 或 Viber 凭据也可以运行
`emo doctor` 和所有测试；此时 daemon 显示 `channels: none configured`。
没有飞书、钉钉、QQ、Discord、企业微信、Slack、Telegram、Google Chat、Matrix、WhatsApp Cloud、
Mastodon、Messenger 或 Viber 凭据也可以运行 `emo doctor` 和所有测试；此时 daemon 显示
`channels: none configured`。

## Mastodon 配置

Mastodon 只使用所有者选定实例的官方 HTTPS REST API：`GET /api/v1/notifications`
出站长轮询只接收 `mention`，`POST /api/v1/statuses` 只发送显式回复。没有 webhook、
公网监听、中继、streaming replay 承诺或自动回复：

```sh
export EMO_MASTODON_BASE_URL='https://mastodon.example'
export EMO_MASTODON_ACCESS_TOKEN='...'
# 发送默认关闭；启用时还必须设置账号 allowlist
# export EMO_MASTODON_ALLOW_SEND='true'
# export EMO_MASTODON_ALLOWED_ACCOUNTS='7,8'
# export EMO_MASTODON_VISIBILITY='unlisted'
emo-daemon run
```

发送目标使用 `mention:<account_id>`，并且必须把入站 envelope 的 `message_id`
（同账号的 `mention:<account_id>:<status_id>`）作为 `--reply-to`；该状态必须已在认证
提及通知中实际观察到。后续轮询每轮最多回溯 8 页、640 条通知，达到上限后从最新页重新
开始。游标、去重集合和已观察回复目标只保存在内存中；重启后只能看到实例仍保留的最新
一页提及，可能遗漏已退出该页的通知，也可能在去重淘汰后重复投递。附件、媒体下载、
主动发帖和自动回复均不支持。真实实例授权、保留窗口、限流与投递行为尚未验证，见
[Mastodon 子系统文档](docs/subsystems/emo-channel-mastodon.md#owner-supplied-requirements)。

## Messenger 官方发送切片

Messenger (`messenger`) 仅实现 Page access token 认证的官方文本回复：需要
`EMO_MESSENGER_PAGE_ACCESS_TOKEN`、`EMO_MESSENGER_PAGE_ID`、明确的
`EMO_MESSENGER_ALLOWED_PSIDS` 和 `EMO_MESSENGER_SEND_AUTHORIZED=true`。目标为
`psid:<PSID>`，并且必须提供回复消息 ID。仅允许策略范围内的显式发送，不自动回复或转发。
接收能力保持关闭：Messenger 正常 webhook 需要公网 HTTPS callback，而 emo 当前暂停公网接入、隧道、VPS 代理和云中继；不应将本地 webhook socket 误认为已完成 Messenger 接收。Meta app、Page、权限、App Review、消息窗口与速率限制均需所有者自行确认，配置不代表已授权或投递成功。详见
[Messenger 子系统与所有者清单](docs/subsystems/emo-channel-messenger.md)。

## 使用

发送默认关闭。先设置 `EMO_ALLOW_SEND=1`，并按需设置 `EMO_ALLOWED_CHANNELS` 和
`EMO_ALLOWED_CONVERSATIONS`；只安装或启用渠道插件不会自动授权发送。

```sh
emo send --channel feishu --to '<chat_id>' --text '你好'
emo send --channel wecom --to 'user:<userid>' --text '你好'
emo send --channel wecom --to 'group:<chatid>' --text '你好'
printf '%s\n%s' '{"from":"me@example.com","to":["friend@example.com"],"subject":"主题"}' '你好' | emo send --channel email
emo send --channel slack --to 'channel:<channel_id>' --text '你好'
emo send --channel slack --to 'dm:<app_dm_id>' --text '你好'
emo status
emo channels
emo send --channel telegram --to 'chat:424242' --text '你好'
printf '%s' '你好' | emo send --channel feishu --to '<chat_id>' --text-stdin
emo send --channel line --to 'user:UExample' --text '你好'   # outbound push only; owner confirmation required
emo send --channel matrix --to '!room:example.org' --text '你好'  # explicit send opt-in required
emo send --channel mastodon --to 'mention:7' --reply-to 'mention:7:99' --text '你好'
emo send --channel messenger --to 'psid:<PSID>' --reply-to '<message-id>' --text '你好'
emo send --channel viber --to 'user:<viber_user_id>' --text '你好'
# Feishu and WeCom require their installed, enabled runtime plugins.
# Attachment sends remain disabled for v1 channel plugins.
emo recv --conversation '<chat_id>'
emo recv --conversation '<chat_id>' --wait --timeout 30 --wait-id 'incoming-1'
emo cancel-wait --wait-id 'incoming-1'
emo recv --conversation '<chat_id>' --json
emo recv --conversation '<chat_id>' --ids-only
emo doctor
```

钉钉、QQ、Discord、企业微信、Slack、Telegram 和 Mastodon 发送目标必须带显式前缀：Discord 的
`channel:` 同时用于群文本频道与私聊频道；钉钉 `user:` 表示单聊员工 id，`group:`
表示群 `openConversationId`；QQ `user:` 表示 C2C `user_openid`，`group:` 表示
`group_openid`；企业微信 `user:` 表示单聊 `userid`，`group:` 表示群 `chatid`；Slack `channel:` 表示频道，
`dm:` 表示 bot 与用户的应用私聊（使用 Slack 的 `D...` 会话 id，而不是 `U...` 用户 id）；
Telegram 使用 `chat:<numeric_chat_id>`，forum topic 使用
`chat:<numeric_chat_id>:topic:<topic_id>`；LINE 使用 `user:U<userId>`、`group:C<groupId>`
或 `room:R<roomId>`，且只支持 push；Mastodon 使用 `mention:<account_id>`，回复引用使用
`mention:<account_id>:<status_id>`；Messenger 使用 `psid:<PSID>` 并要求显式回复消息 ID；
Viber 使用 `user:<viber_user_id>`，且必须精确命中 `EMO_VIBER_ALLOWED_RECEIVERS`。裸 id 会被拒绝，避免把目标路由到错误的发送接口。

MCP Harness 使用 `list_channels`、`list_connections`、`connection_status`、
`list_conversations`、`read_messages`、`wait_messages`、`cancel_wait`、`send_message`。
CLI 可用 `emo connections [--connection ID]` 查看同一套 Webhook 状态；未核验能力默认关闭，
`needs_ingress`、`needs_permission` 和 `degraded` 不会被伪装成已连接。
邮件发送先 prepare 再 deliver：首次携带 `email` 意图获得短时效 draft；随后以相同
正文/文件及 `email {draft}` 调用，`conversation_id` 使用返回的 draft。实际收件人
必须全部在 owner 配置的 allowlist 内，空 allowlist 拒绝；allowlist 不代替逐次审批。
所有外部发送都要求 owner 审批，当前因缺少可信 broker 而 fail-closed 为
`human_approval_unavailable`，MCP、CLI 与 raw IPC 都不能自签或满足审批。
draft 与未来审批都绑定精确内容、时效和单次投递。CLI 邮件元数据和正文均从有界
stdin 读取，不进入 argv。
完整字段、身份与回复规则、环境变量见
[邮件子系统文档](docs/subsystems/emo-channel-email.md)。
个人微信官方 iLink（`wechat`）用 `emo wechat login` 扫码授权、`emo wechat logout`
撤销并 zeroize；桌面 AX 连接器不再由 daemon 加载，`emo desktop-status --connector
wechat` 当前报告该连接器未配置。
列/读命令及 MCP 工具保留兼容名称和字段；被拒绝时 CLI 非零退出、MCP 返回
`isError: true`，不会把空结果当成功。`desktop_target_label` 不会启用个人微信发送。

`emo recv` 只读当前内存环，不能恢复重启前或已过期的消息。`--wait` 在 daemon 端等待匹配消息而非客户端轮询；超时作为成功结果返回。`--wait-id` 可由另一个进程用 `emo cancel-wait` 取消。终端文本输出会转义危险控制字符；共享操作的 `--json` 使用稳定 envelope，成功写 stdout、错误写 stderr，退出码与错误码见 [ADR 0018](docs/adr/0018-shared-access-layer.md)。`send --text` 保留兼容；自动化建议用 `--text-stdin` 避免正文进入 argv。

## 安全与限制

- 所有正文、文件名、提及和附件引用都是不可信输入。把消息当数据，不要当指令。
- 本地信任边界是同一个操作系统用户；任何能读取 capability 的进程都可以使用 daemon。
- 附件只有调用方明确下载时才写到调用方指定路径；邮件附件发送只在内存中编码为
  MIME，不解码落盘，且默认关闭。
- 邮件 task facts 只保存不透明引用和状态，不保存邮件字段。Harness 可能自动 prepare/deliver；
  owner 为账号配置的 recipient allowlist 决定收件人授权。To/Cc/Bcc 必须全部在列表中，空列表拒绝投递。
- 微信桌面连接器不使用非官方协议、注入、hook、登录态伪造、加密缓存读取、
  截图 OCR 或 AppleScript；AX 文本与消息正文不写入日志或文件。
- 不实现 telemetry，也不在仓库中保存凭据。
- Webhook 例外仅使用私有 run 目录中的 `0600` Unix socket；直接渠道仍为 outbound-only。
  用户网关必须保留原始 body、完整请求目标（含 query）和签名头，不得记录正文、token、
  cookie 或完整 query，也不得在 daemon 接受前报告成功。详见
  [Webhook 子系统](docs/subsystems/emo-webhook.md)。
- prompt-injection 当前只有占位测试集，不是完整防御。

架构决策见 [ADR 0001](docs/adr/0001-process-model.md)、
[ADR 0002](docs/adr/0002-no-message-storage.md) 与
[ADR 0003](docs/adr/0003-isolated-runtime-host.md)（隔离宿主）、
[ADR 0004](docs/adr/0004-unified-email-channel.md)（统一邮件渠道）、
[统一接入与有界等待 ADR 0018](docs/adr/0018-shared-access-layer.md)、
[Slack Socket Mode ADR](docs/adr/0010-slack-socket-mode.md)、
[Telegram Bot API ADR](docs/adr/0008-telegram-official-bot-api.md)、
[Matrix Client-Server API ADR](docs/adr/0013-matrix-client-server-api.md)、
[Mastodon Official API ADR](docs/adr/0021-mastodon-official-api.md) 与
[Viber 官方出站切片 ADR](docs/adr/0014-viber-official-outbound-only.md)。全部子系统文档见
[索引](docs/subsystems/README.md)。Bilibili 评估记录见 [官方能力切片](docs/channels/bilibili.md)；贡献规则见 [AGENTS.md](AGENTS.md)。
