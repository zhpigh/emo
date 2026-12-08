# emo 微信真实收发验收操作清单（主人照做）

适用版本：包含 daemon 托管扫码登录的发布版。
在更早的版本上这套子命令根本不存在 —— `emo wechat login` / `emo wechat logout` 是随 daemon 托管扫码登录一起加进来的，照本清单走只会得到「命令不存在」。
本清单只走官方路径：终端扫码 + 官方 iLink 接口。不用桌面微信自动化、不用 AX、不用非官方个人号协议、不开公网入口。

**这份清单本身不是验证证据。** 截至写作时，emo 的官方 iLink 通道**还没有做过真实双账号往返验证**：仓库里的单元测试只跑 fake transport，fixture/loopback 只能证明传输与隐私边界，**不能当成真实投递证据**，也不证明真实扫码可用。真实扫码、真实入站、真实出站闭环，都要靠你（主人）按下面步骤自己跑一遍，跑完才算数。

每一步都写明「应该看到什么」和「不对时怎么退」。任何一步失败就停在原地，把那一行的实际输出发回给 emo，不要自己改配置重试。

---

## 第 0 步：准备环境（只做一次）

在**你自己的终端**里执行（不要用 sudo，不要把任何值发到聊天里）：

```sh
export EMO_HOME="$HOME/.local/share/emo"
mkdir -m 700 -p "$EMO_HOME"
export EMO_WECHAT_ILINK=1
```

说明：
- `EMO_HOME` 必须是一个绝对路径，后面每条 `emo` 命令都带 `--home "$EMO_HOME"`，两者必须是同一个绝对路径。
- `EMO_WECHAT_ILINK=1` 是官方 iLink 通道的开关。**不设** `EMO_WECHAT_ILINK_TOKEN` / `EMO_WECHAT_ILINK_USER_ID`，走扫码路径。
- 发送需要另外开一个开关（见第 6 步）。扫码和接收**不需要**它 —— 登录不是发送动作。
  （这条以本清单适用的发布版为准：登录由通道 opt-in（`EMO_WECHAT_ILINK=1`）单独授权，不查发送策略。在更早的版本上 `emo wechat login` 子命令还不存在，这一步根本没法做。）

如果 daemon 已经在跑（用的是旧环境变量），先停掉，避免它带着旧环境继续跑：

```sh
emo-daemon stop --home "$EMO_HOME"
```

---

## 第 1 步：确认通道已加载

```sh
emo --home "$EMO_HOME" channels
```

**应该看到**：输出里有 `wechat` 这一行。此时它多半是 `connected=false`（还没登录，正常）。
如果**没有** `wechat` 这一行，说明 daemon 没读到 `EMO_WECHAT_ILINK=1`：
停掉 daemon，确认 `export EMO_WECHAT_ILINK=1` 在**同一个终端**里，重新执行本步。

（`channels` 只显示 `connected=` 等几个布尔值。想看 readiness 用 `emo --home "$EMO_HOME" doctor`，它会多打一行 `readiness=`，登录前是 `missing_credentials`。）

---

## 第 2 步：扫码登录（这是唯一需要你本人操作的一步）

```sh
emo --home "$EMO_HOME" wechat login
```

**应该看到**：
1. 终端画出一个二维码（半块字符），下面跟一行 `Scan with WeChat on the phone, or open: https://...`。
   - 只想拿 URL、不画图，就用 `emo --home "$EMO_HOME" wechat login --no-qr`，它只打印那个 URL，用手机打开它。
   - 另外：如果 stderr 不是交互终端（输出被重定向到文件或管道），emo 本来就不画二维码，只打印 URL。这种情况下直接用手机打开那一行 URL 即可。
2. 用**手机微信**扫码 → 终端出现 `scanned; confirm on the phone`。
3. 在手机上确认。如果官方流程要求一个数字，终端会提示 `enter the number shown in WeChat on the phone`，**直接在终端里输入数字回车**。
   - 这个数字只从 `/dev/tty` 读，不进命令行参数、不进环境变量。输错会再提示一次；连续输错会变成 `too many wrong numbers; try again later`（等一会儿再来）。
4. 成功时终端打印 `connected; the session is held in daemon memory only`，**退出码 0**。

**不对时怎么退**：
- `WeChat iLink is not enabled; set EMO_WECHAT_ILINK=1 and restart the daemon` → 回第 1 步。（这条是**错误行**，格式 `emo: ipc_error: daemon IPC failed: WeChat iLink is not enabled; ...`）
- `QR code expired; start a new login` → 重新跑一次 `emo wechat login`（登录窗口 8 分钟，官方二维码本身也会过期）。
- `login window elapsed; start a new login` → 重新跑一次。
- `this bot is already bound elsewhere; no new credential was issued to emo` → 这个 bot 已经绑在别处了，emo 不会拿到凭据。换一台机器/换一个 bot 再试，不要绕过。
- `login confirmed for a non-official host; nothing was installed` → 官方返回了非官方 baseurl，emo 拒绝安装。停下报告。
- `unrecognized login status; nothing was installed` → 官方 beta 协议变了，停下报告。
- `login confirmed without complete credentials; nothing was installed` → 官方没同时给出 token / user id / bot id，emo 没装任何东西。停下报告。

（上面第 2 条起是**终端里打印的状态原文**：它们是登录流程的终态，CLI 打完这行后退出码是 `1`（非 0），不算成功。如果某一步是彻底失败、拿不到状态，CLI 会打印一行 `emo: ipc_error: <说明>`，说明文字里仍然带着 daemon 返回的原因。）

**关于凭据**：bot token 只在 daemon 内存里，不落盘、不进日志、不进命令行、不跨 IPC 传给 CLI。
**daemon 重启 = 登录失效**，需要重新扫码。这是设计如此。

---

## 第 3 步：确认已连上

```sh
emo --home "$EMO_HOME" channels
emo --home "$EMO_HOME" doctor
```

**应该看到**：
- `channels` 里 `wechat` 那行是 `connected=true`
- `doctor` 里 `wechat` 那行是 `readiness=live_verified`

如果还是 `connected=false`：daemon 已经在轮询官方长轮询，第一次成功轮询后才会变 true。等一轮长轮询结束（默认最长约 35 秒）再看一次。
如果 `readiness=implemented_but_unverified`：说明凭据已经装上了，但官方长轮询还没成功过一次。再等一会儿；持续如此就停下报告。

---

## 第 4 步：真实入站 + 拿到两个账号的 id（这一步验证「能收到」）

这一步有两个微信号参与：

- **A** = 扫码授权的那个微信（也就是你的账号）
- **B** = 另一个微信号

让 A 和 B **各给 bot 发一条纯文字消息**（bot 是它们的一个联系人）。然后：

```sh
emo --home "$EMO_HOME" recv --wait --timeout 60
```

**应该看到**：两行，形如

```
[时间戳] wechat <A的id> <消息ID>
正文
[时间戳] wechat <B的id> <消息ID>
正文
```

把 `<A的id>` 和 `<B的id>` **都记下来**，第 6 步要用。
- 想只看元数据、不打印正文，用 `emo --home "$EMO_HOME" recv --ids-only`。
- `recv` 只是从 daemon 的内存环里读，**不会取走消息**，游标也不会自己往前走：不带 `--after` 时，重复跑同一条命令会**再读到同样的消息**。想接着往下读，把上一轮最后一条的消息 ID 用 `--after <消息ID>` 传进去。
- 所以一次把两个账号的消息都收全：等 A 和 B 都发完再读；只收到一个就再让没发言的那个发一条，然后重读（带 `--after` 跳过已读过的）。

**不对时怎么退**：
- 一直等不到 → 那个号可能还没把消息发给 bot（不是发给另一个人）。确认发的是 bot。
- 消息**根本没出现** → 说明这条不满足「direct + 单条 text」的条件（群聊、图片、语音、文件、空正文、超过 1 MiB 的正文都会被按设计直接丢弃，不会进环）。换一条纯文字再试。

---

## 第 5 步：想清楚「回复谁」——允许列表规则（重要，先读完再操作）

emo 默认**只允许回复登录者本人**。规则是这样：

- 没设 `EMO_WECHAT_ILINK_ALLOWED_TARGETS` 时，登录成功后自动把 **A 自己的 id** 作为唯一目标。
- 一旦你**显式**设了这个变量，允许列表就**完全由你决定**：登录者本人**不会**被自动加进去，必须你自己写上 A 的 id。

所以：

- **只想验「A 发 → 机器人收 → 机器人回 A」**：不用配允许列表，直接进第 6 步。目标是 A 的 id。
- **想验「A 和 B 都能收」**：必须在第 6 步之前把允许列表设成 `A的id,B的id` 两个，并且**改完要重启 daemon 并重新扫码**。

> 补充一个真实的坑：未配允许列表时，emo 自动放进允许列表的是**扫码登录返回的登录者 id**，而第 4 步 `recv` 里看到的是**入站消息的发送方 id**。官方协议里这两个是同一个 id 空间，所以正常情况下两者相同 —— 但这一步只有真实跑一次才能确认。如果第 6 步报「不在允许列表」，就说明两者在你的账号上不一致：把第 4 步记下的 id 显式写进 `EMO_WECHAT_ILINK_ALLOWED_TARGETS`，重启 daemon 重新扫码再试。

还有一条容易踩的限制：**每次重新登录（重新扫码）都会清空已建立的对话上下文**。也就是说改完允许列表重新扫码之后，**A 和 B 需要各再发一条消息**，才能回复他们。否则发送会报 `requested item was not found`（出站要用对方那条消息带来的上下文，对方没先发过就发不出去）。

---

## 第 6 步：真实出站（这一步验证「能回」）

### 6a. 需要回复 B 时：先配允许列表并重新登录

只在第 5 步选了「A 和 B 都能收」时才需要这一步：

```sh
export EMO_WECHAT_ILINK_ALLOWED_TARGETS='<A的id>,<B的id>'
emo-daemon stop --home "$EMO_HOME"
```

然后**重新扫码登录**（第 2 步），并**让 A 和 B 各再发一条消息**（第 4 步，再收一次并记下 id，应该和之前一样）。

> 注意：`EMO_WECHAT_ILINK_ALLOWED_TARGETS` 里必须是精确的 id（不能是前缀/通配符），最多 256 个，每个不超过 512 字节。

### 6b. 打开发送开关

发送需要显式授权。在**同一个终端**里：

```sh
export EMO_ALLOW_SEND=1
emo-daemon stop --home "$EMO_HOME"      # 让 daemon 用新环境重启
```

（`emo` 命令在 daemon 没跑时会自动拉起它；这里 stop 是为了确保它带着新的 `EMO_ALLOW_SEND=1` 重启。）

### 6c. 发第一次，拿一次性确认

**正文必须固定**，后面两次要用完全一样的正文（approval 绑定了正文长度和 SHA-256）：

```sh
BODY='emo 微信验收测试'
printf '%s' "$BODY" | emo --home "$EMO_HOME" send --channel wechat --to '<目标id>' --text-stdin
```

**应该看到**：一个 `approval_pending` 的 JSON，里面有 `approval_id` 和 `confirmation_code`，stderr 打印 `NOT SENT: explicit confirmation required...`。
**此刻还没有发出去**，这是设计如此：发送必须逐次、显式确认。
（这一步的退出码是 `3`，表示「只创建了 approval，没发出去」，不是失败。）

### 6d. 带确认码重发（同一条命令，加上两个值）

> **前置：6d 要求安装的是修掉「CLI 重复读取 stdin」的那个版本。**
> 未修的版本上，6c（只拿 approval）能跑通，但 6d 一定失败：CLI 在解析参数时把 stdin 读了两次（正文分支读一次，确认发送分支又读一次），第二次读到 EOF，于是报
> `emo: invalid_input: invalid input: --text-stdin requires a non-empty body on stdin`（退出码 `2`）。
> **这是已知的 CLI 缺陷，不是你的配置问题**，也不是扫码或允许列表出了问题 —— 别去改 `EMO_HOME`、允许列表或重新扫码。修好这个缺陷的版本合入之前，6d 这条命令请当成「还不可用」；等它修好了再回来跑这一步。
> 判断你在哪个版本：只要 6d 报上面这句 `--text-stdin requires a non-empty body on stdin`，就是这个缺陷；如果 6d 直接返回 `sent`，说明你的版本已经带上修复。

```sh
printf '%s' "$BODY" | emo --home "$EMO_HOME" send --channel wechat --to '<目标id>' --text-stdin \
  --approval-id '<approval_id>' --confirmation-code '<confirmation_code>'
```

**应该看到**：一个 `sent` 结果（JSON 里 `"status": "sent"`）。**目标号的手机上应该收到这条消息** —— 这就是「真实账号发出 → 客户端收到 → 显式授权后回复 → 对方收到」的闭环。

> 这一步目前**还没有任何真机证据**：emo 的官方 iLink 通道至今没跑过一次真实出站。以上是「照着做会得到什么」的预期，不是「已经验证过会成功」。只有你自己跑完、在对方手机上看到这条消息，这一版才算过了出站这一关。

> approval 有效期 5 分钟。过期就重做 6c 拿新的。

**不对时怎么退**：

先说清楚这一步（6d）的错误怎么读：CLI 的失败行格式是 `emo: <错误码>: <说明>`。在 6d 这条「已确认发送」的命令上，daemon 只保留两种专门错误码 —— `invalid_send_confirmation`（approval 本身有问题）和 `send_confirmation_required`；**其余所有发送失败都归到 `internal_error`**，具体原因写在说明文字里。所以**按说明文字判断，不要只看错误码**。

- 报 `--text-stdin requires a non-empty body on stdin` → 撞上了上面说的已知 CLI 缺陷（重复读 stdin），**不是**配置问题。别改配置、别重新扫码；等修好这个缺陷的版本。
- 说明文字里出现 `channel or conversation is not permitted by policy` → 目标不在允许列表。回第 5 步：要么改用 A 的 id（不配允许列表），要么把目标 id 写进 `EMO_WECHAT_ILINK_ALLOWED_TARGETS` 并重启重新登录。
- 说明文字里出现 `requested item was not found` → 该目标还没给 bot 发过消息（出站需要对方先发过一条来建立上下文），或者刚才重新登录过 → 让对方再发一条。
- 错误码 `invalid_send_confirmation`，说明文字 `send confirmation is invalid, expired, or already used` → approval 过期了，或者第二次的正文和第一次不完全一样（approval 绑定了目标、正文长度和 SHA-256）→ 重做 6c/6d。
- 说明文字里出现 `delivery outcome is unknown; do not retry or reapprove automatically` → 已经发出但官方没给确定结果，**不要重发**，等对方回或再观察。
- 说明文字里出现 `channel authorization was revoked or is unavailable; do not retry or reapprove automatically` → 官方撤销了这次授权（返回码 `-14` / `401` / `403`），emo 已经把 token 清零。停下报告，不要重试。
- 其他说明文字（`channel operation failed: ...`）→ **不要自己判断成「没发出去」**：如果失败发生在网络请求之后、官方没给确定结果，emo 会明确写出 `delivery outcome is unknown`；一旦看到的是别的说明，就按「结果未知」处理——**先问对方有没有收到，再决定要不要重发**，不要直接重跑 6d。

> 对照：如果同样的情况发生在 6c（第一次、只拿 approval 的那条命令）上，`policy_denied` 和 `not_found` 是分开的两个错误码，可以直接按码判断。

---

## 第 7 步：撤销与收尾

```sh
emo --home "$EMO_HOME" wechat logout
```

**应该看到**：`WeChat iLink session revoked and zeroized`。

---

## 第 8 步：确认「正文不落盘」

```sh
emo --home "$EMO_HOME" doctor
```

**应该看到**：no message persistence 检查是 `PASS`。
再顺手确认一次：把上面测试用的那句正文在 `$EMO_HOME` 里 grep 一遍，应该搜不到：

```sh
grep -r 'emo 微信验收测试' "$EMO_HOME" 2>/dev/null || echo 'not persisted'
```

**应该看到**：`not persisted`。

---

## 验收判定

全部满足才算通过（缺一不可）：

- [ ] 第 2 步扫码成功，终端显示 `connected; the session is held in daemon memory only`，退出码 0
- [ ] 第 3 步 `emo doctor` 里 `wechat` 是 `readiness=live_verified`
- [ ] 第 4 步 **A 和 B 发出**的消息都被 `emo recv` 收到
- [ ] 第 6 步显式确认后发出，**目标号手机上收到**（6d 要求装的是修掉重复读 stdin 的那个版本，见第 6 步的前置说明；未修版本上这一步无法完成）
- [ ] 第 7 步 logout 成功
- [ ] 第 8 步 `doctor` 的不落盘检查 PASS，且 grep 不到正文

任一项没通过，就**不要**把这一版当成「微信真实收发已验证」。这一版的发布说明会照实写「含扫码登录，但未做真实双号往返验证」。

---

## 常见失败与含义

| 现象 | 含义 |
| --- | --- |
| `WeChat iLink is not enabled; set EMO_WECHAT_ILINK=1 and restart the daemon` | daemon 没加载 wechat 通道，`EMO_WECHAT_ILINK=1` 没传进去 |
| `QR code expired` / `login window elapsed` | 8 分钟登录窗口或官方二维码过期，重跑 `emo wechat login` |
| `too many wrong numbers` | 手机上显示的数字输错多次，等官方恢复 |
| `this bot is already bound elsewhere` | 这个 bot 绑在别处，emo 拿不到凭据 |
| `login confirmed for a non-official host` / `unrecognized login status` | 官方返回了非官方 baseurl，或 beta 协议变了；停下报告 |
| `channel or conversation is not permitted by policy` | 发送目标不在允许列表（见第 5 步） |
| 6d 报 `--text-stdin requires a non-empty body on stdin` | 已知 CLI 缺陷：确认发送分支重复读取 stdin。未修版本上 6d 一定失败，**不是配置问题**；等修好该缺陷的版本 |
| 出站 `requested item was not found` | 目标没先给 bot 发过消息，或重新登录后上下文被清了 |
| `send confirmation is invalid, expired, or already used` | approval 过期，或重发时正文和第一次不完全一样 → 重做 6c/6d |
| `channel authorization was revoked` | 官方撤销了授权（`-14` / `401` / `403`），emo 已把 token 清零；停下报告 |
| 收不到消息 | 那个号不是在跟 bot 聊天；或该条不满足 direct + 单条 text（含空正文、超大正文） |
| `delivery outcome is unknown` | 已经发出但官方没给确定结果，**不要重发** |
| 其他 `channel operation failed: ...` | 结果未知：先问对方有没有收到，再决定要不要重发 |

## 不要做的事

- 不要把 token、手机验证码、任何凭据发到聊天里、issue、PR 或日志。
- 不要为了「让它跑通」去开公网入口、用中继、或改用桌面 AX 自动化。
- 不要在正文里放真实敏感信息来「顺便测一下」——正文本来就不落盘，但退出码和失败信息里也可能带出片段。
