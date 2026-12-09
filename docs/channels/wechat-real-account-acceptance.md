# emo 微信真实收发验收操作清单（主人照做）

适用版本：包含 daemon 托管扫码登录的发布版（`emo wechat login` / `emo wechat logout` 随这一版一起进来）。
在**没有**这套扫码登录子命令的更早版本上，本清单跑不起来 —— 照着走只会得到「命令不存在」。
本清单只走官方路径：终端扫码 + 官方 iLink 接口。不用桌面微信自动化、不用 AX、不用非官方个人号协议、不开公网入口。

**这份清单本身不是验证证据。** 仓库里的单元测试只跑 fake transport，fixture/loopback 只能证明传输与隐私边界，**不能当成真实投递证据**。真实扫码、真实入站、真实出站闭环，只能靠你（主人）按下面步骤自己跑一遍，跑完才算数。

**2026-12-09 曾在官方 iLink 通道上真实跑过一轮入站与出站，只涉及一个账号**，结果记录在「已完成的真实收发记录」一节。**本清单整体并未跑完**：第 4 步要求的「A 和 B 各发一条」未执行，第 7、8 步也没有与这次收发在同一次会话内完成。**所以这份记录不代表「按本清单跑完过一轮真实收发」，也不代表「往返闭环已验证」** —— 那条出站没有拿到对方的回执。

每一步都写明「应该看到什么」和「不对时怎么退」。任何一步失败就停在原地，把那一行的实际输出发回给 emo，不要自己改配置重试。

---

## 第 0 步：准备环境（只做一次）

在**你自己的终端**里执行（不要用 sudo，不要把任何值发到聊天里）：

```sh
export EMO_HOME="$HOME/.local/share/emo"
mkdir -m 700 -p "$EMO_HOME"
export EMO_WECHAT_ILINK=1
export EMO_ALLOW_SEND=1
```

说明：
- `EMO_HOME` 必须是一个绝对路径，后面每条 `emo` 命令都带 `--home "$EMO_HOME"`，两者必须是同一个绝对路径。
- `EMO_WECHAT_ILINK=1` 是官方 iLink 通道的开关。**不设** `EMO_WECHAT_ILINK_TOKEN` / `EMO_WECHAT_ILINK_USER_ID`，走扫码路径。
- `EMO_ALLOW_SEND=1` 是发送开关，第 6 步要发消息时必须开。
  （这条以本清单适用的发布版为准：登录由通道 opt-in（`EMO_WECHAT_ILINK=1`）单独授权，不查发送策略。在没有扫码登录子命令的更早版本上，这一步根本没法做。）

> **为什么发送开关在这里就 export，而不是等到第 6 步**：`EMO_ALLOW_SEND` 必须进 **daemon 进程**的环境才生效，而 daemon 的环境只在它启动的那一刻定下来。所以要换环境就得重启 daemon，而**daemon 重启会让登录失效**（token 只在 daemon 内存里，见第 2 步）。
> 于是唯一能一次跑通的顺序是：**先把所有环境变量设好 → 重启 daemon → 然后才扫码登录 → 之后再也不重启**。把 `export EMO_ALLOW_SEND=1` 放到扫码之后，就等于要求你再重启一次、再扫码一次。

如果 daemon 已经在跑（用的是旧环境变量），先停掉，让下一个 daemon 用上面这组新环境变量起来：

```sh
emo-daemon stop --home "$EMO_HOME"
emo-daemon check-stopped --home "$EMO_HOME"
```

**应该看到**：`stop` 打印 `emo-daemon stopping (request acknowledged; exit not verified)`，然后 `check-stopped` 打印 `home lock is free at the time of this check; verify the old process has also exited`。

（`stop` 只是**请求** daemon 退出、不等它退出；`check-stopped` 确认锁已释放，才说明下一个 daemon 会是新环境起来的。详见第 6 步 6a 的说明。）

> **如果这是你第一次用 emo、daemon 从来没跑过**，上面两条都会报错 —— 这是**正常的**，不是故障：
> - `stop` 报 `Error: Custom { kind: Other, error: "daemon is unavailable" }`（退出码 `1`）—— 因为压根没有 daemon 在跑可停。
> - `check-stopped` 报 `Error: Os { code: 2, kind: NotFound, message: "No such file or directory" }`（退出码 `1`）—— 因为 daemon 从没启动过，锁文件还没被创建过。
>
> 这两种情况下**直接跳过这两条，继续第 1 步**。真正要确认的是「**没有 daemon 在跑**」：第一次用的时候天然就没有；后面再用时，如果 `check-stopped` 报上面那串 `home lock is free...` 才说明旧 daemon 已经退出、锁已释放。
> 反过来，`check-stopped` 报 `Error: Contended`（退出码 `1`）说明**旧 daemon 还活着、锁还被占着** —— 这时候别往下走，先把旧 daemon 停掉（再跑一次 `stop`）再继续。

> **这一步是整份清单里唯一一次重启 daemon 的机会。** 第 2 步扫码之后，**不要再执行 `emo-daemon stop`**，也不要 kill daemon 进程 —— 那会让登录失效，你得从头重新扫码。第 6 步 6b 只做「确认登录仍然有效」，不重启。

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

> **硬约束：扫码之后不要再重启 daemon。**
> 从这一刻起，**不要再执行 `emo-daemon stop`，也不要 kill daemon 进程**。任何一次 daemon 重启都会：清掉内存里的 token（登录失效）；把「不配允许列表时自动加入的登录者 id」也一起清掉（因为它只在扫码那一次被装进去）；并清空已建立的对话上下文。
> 后果是下一次发送必然失败，而且失败文案会把你引到错误的方向上 —— 具体见第 6 步 6c 开头和最后那张失败表。
> 如果你确实需要重启 daemon（比如改了环境变量），那就在**扫码之前**重启，并且重启之后**重新扫码**。

---

## 第 3 步：确认已连上

```sh
emo --home "$EMO_HOME" channels
emo --home "$EMO_HOME" doctor
```

**应该看到**：
- `channels` 里 `wechat` 那行是 `connected=true`
- `doctor` 里 `wechat` 那行是 `readiness=live_verified`

`readiness=live_verified` 的含义是「**至少成功完成过一次官方长轮询往返**」，**和有没有收到过消息无关**（收到消息是第 4 步的事）。扫码之后**立刻**读到 `readiness=implemented_but_unverified` 是**正常的**：它表示「凭据已经装上了，但第一次长轮询还没返回」。官方长轮询最长会挂满约 35 秒才返回，所以：

- 扫码后**等满约 40 秒**再读一次。
- 只有**等满 40 秒之后仍然是 `implemented_but_unverified`** 才是异常 —— 那说明一次长轮询都没成功过，停下报告。
- 长轮询超时本身也算一次成功往返，所以 `live_verified` 通常在扫码后一分多钟内就会出现。

（官方长轮询默认最长 35 秒；可用 `EMO_WECHAT_ILINK_POLL_TIMEOUT_MS` 调整，取值范围 5000..60000 毫秒。本清单按默认 35 秒写。）

---

## 第 4 步：真实入站 + 拿到两个账号的 id（这一步验证「能收到」）

这一步有两个微信号参与：

- **A** = 扫码授权的那个微信（也就是你的账号）
- **B** = 另一个微信号

让 A 和 B **各给 bot 发一条纯文字消息**（bot 是它们的一个联系人）。然后：

```sh
emo --home "$EMO_HOME" recv --wait --timeout 60
```

**应该看到**：**至少一行**，形如

```
[时间戳] wechat <A的id> <消息ID>
正文
```

`--wait` 在环里出现**第一条**匹配消息时就返回，**不会等齐两条**。所以如果只看到一行，那是另一个人的消息**还没到环里**，不代表没收到。

要收齐 A 和 B 两条：**先让 A 和 B 都发完**，再跑一次**不带 `--wait`** 的 `emo --home "$EMO_HOME" recv`（它一次读到环里的全部匹配消息，默认 50 条）。还是只有一条的话，等一会儿再跑一次，或让对方再发一条。

把 `<A的id>` 和 `<B的id>` **都记下来**，第 6 步要用。
- 想只看元数据、不打印正文，用 `emo --home "$EMO_HOME" recv --ids-only`。
- `recv` 只是从 daemon 的内存环里读，**不会取走消息**，游标也不会自己往前走：不带 `--after` 时，重复跑同一条命令会**再读到同样的消息**。想接着往下读，把上一轮最后一条的消息 ID 用 `--after <消息ID>` 传进去。
- 环里的消息有 **10 分钟**的存活时间（TTL）。隔太久再读，早先的消息就已经不在环里了 —— 那时候要重新让对方发一条。

**不对时怎么退**：
- 一直等不到 → 那个号可能还没把消息发给 bot（不是发给另一个人）。确认发的是 bot。
- 消息**根本没出现** → 说明这条不满足「direct + 单条 text」的条件（群聊、图片、语音、文件、空正文、超过 1 MiB 的正文都会被按设计直接丢弃，不会进环）。换一条纯文字再试。

---

## 第 5 步：想清楚「回复谁」——允许列表规则（重要，先读完再操作）

emo 默认**只允许回复登录者本人**。这里有两个**不同的 id**，务必分清：

| id | 从哪来 | 你能看见吗 |
| --- | --- | --- |
| **登录者 id**（官方协议里的 `ilink_user_id`） | 扫码登录成功时官方返回 | **看不见**。它只存在 daemon 内存里，不进 IPC、不进 CLI 输出、不落盘 |
| **发送方 id**（入站消息里的 `from_user_id`） | 对方给 bot 发消息时官方带上 | **看得见**。第 4 步 `recv` 打印出来的就是这个 |

规则是这样：

- 没设 `EMO_WECHAT_ILINK_ALLOWED_TARGETS` 时，登录成功后 emo 自动把**登录者 id**（`ilink_user_id`）作为唯一目标。
- 一旦你**显式**设了这个变量，允许列表就**完全由你决定**：登录者本人**不会**被自动加进去，必须你自己写上。

**这两个 id 不一定是同一个值，代码没有做任何等价化。** 官方协议把它们分开定义，而 emo 只是分别使用：允许列表隐式加入的是 `ilink_user_id`，而第 6 步出站比对的却是第 4 步看到的 `from_user_id`。在真实账号上它们是否相等，只有跑一次才知道 —— 仓库里没有真实凭据，任何测试都给不出答案。

所以：

- **首选路径（推荐先走这条）**：**不配允许列表**，只验「A 发 → 机器人收 → 机器人回 A」。这条不需要你手上有任何 id。
- **「A 和 B 都能收」这条分支有风险**：它需要允许列表里**同时**写上「登录者 id」和「对方发送方 id」。但**登录者 id 你拿不到**（见上表），所以这条分支**在只靠本清单能拿到的信息下不可完成**；如果你确实要走这条分支，登录者 id 需要你另外从官方渠道确认。**不要**因为这个原因跳过首选路径。

> 另外一条容易踩的限制：**每次重新登录（重新扫码）都会清空已建立的对话上下文**。也就是说改完允许列表重新扫码之后，**A 和 B 需要各再发一条消息**，才能回复他们。否则发送会报 `requested item was not found`（出站要用对方那条消息带来的上下文，对方没先发过就发不出去）。

---

## 第 6 步：真实出站（这一步验证「能回」）

### 6a. 需要回复「不是那个被自动加入允许列表的人」时：配允许列表并重新登录

**只有当 6d 的目标是 B（而不是那个被自动加入允许列表的人）时才需要这一步。** 如果你走的是首选路径（不配允许列表、只回 A），整个 6a 跳过。

> **这一步必须重做扫码，所以它必须发生在第 2 步那次扫码之前。** 换句话说：**如果你已经按第 0 步 → 第 2 步扫码过了，现在想走 6a，就得从头来一遍**（第 0 步设好允许列表 → 重启 daemon → 重新扫码 → 让 A、B 再各发一条）。别在已经扫码的状态下直接改允许列表 —— 那样改完的环境根本没人读。

如果还没扫码，先把允许列表设好，然后**在第 2 步扫码之前**完成重启：

```sh
export EMO_WECHAT_ILINK_ALLOWED_TARGETS='<登录者id>,<A的id>,<B的id>'
emo-daemon stop --home "$EMO_HOME"
emo-daemon check-stopped --home "$EMO_HOME"
```

> `stop` 只是**请求** daemon 退出、不等它退出（它自己打印 `request acknowledged; exit not verified`），所以紧跟一条 `check-stopped` 确认锁已释放；否则旧 daemon 可能还活着、带着**没有**新允许列表的环境继续跑。环境变量必须在**执行 `emo` 的那个终端**里 export。
> **这条 `stop` 之所以能放在扫码之前，正是因为扫码还没发生。** 扫码之后再执行同样的两条，就会把刚建立的登录作废（见第 2 步那条硬约束）。
> 如果 daemon 从来没跑过，`stop` 会报 `daemon is unavailable`、`check-stopped` 会报 `No such file or directory` —— 两种都是正常的，直接往下走（说明第 0 步）。

然后**扫码登录**（第 2 步），并**让 A 和 B 各再发一条消息**（第 4 步，再收一次并记下 id，应该和之前一样）。重新登录会清空对话上下文，所以这一步之后必须让对方重新发一条，否则出站会报 `requested item was not found`。

> **先读这段再决定要不要做这一步。** 允许列表里**至少要同时包含两个不同的 id**：
> 1. **登录者 id**（`ilink_user_id`）—— 不设允许列表时 emo 自动加的就是它；**你拿不到它**，它只在 daemon 内存里，不进 CLI 输出。
> 2. **A / B 的发送方 id**（`from_user_id`）—— 第 4 步 `recv` 里能看到的就是它。
>
> 如果 1 和 2 在你的账号上不是同一个值，那么只写 2 会把登录者本人排除在允许列表之外，6d 必然报「不在允许列表」；而只写 1 则目标不在列表里，同样报「不在允许列表」。
>
> **所以：如果你手上没有登录者 id，这一步就做不成。** 不要在这上面反复试 —— 先按首选路径（不配允许列表）把 A 这一条走通，就算这一版的验收过了大半。需要回复 B 的话，把「6d 报『不在允许列表』且我手上没有登录者 id」这件事回报给 emo，不要继续按本清单绕圈。

> 注意：`EMO_WECHAT_ILINK_ALLOWED_TARGETS` 里必须是精确的 id（不能是前缀/通配符），最多 256 个，每个不超过 512 字节。

### 6b. 确认登录仍然有效（发送开关无法只读确认）

发送需要显式授权。**这一步不需要任何操作** —— `EMO_ALLOW_SEND=1` 已经在第 0 步随其它环境变量一起 export，并且那之后 daemon 已经用这组环境变量重启过了。

> **doctor 显示不了发送开关。** 通道状态里只有「这个通道**能不能**发」这个能力位（`send_text`），没有「**这次运行允不允许**发」这个开关位；而且 `wechat` 的 `send_text` 恒为 `true`，和开关开不开没关系。所以 6b **不能**、也不打算用 doctor 来证明发送开关是开的 —— doctor 能证明的只有一件事：**登录还在**。

先确认登录还在（**不要重启 daemon**，只读状态）：

```sh
emo --home "$EMO_HOME" doctor
```

**应该看到**：`doctor` 里 `wechat` 那行是 `connected=true`、`readiness=live_verified`。

> **这一行只说明登录还在，不能说明发送开关是开的。** doctor 里那行的 `send_text=true` 只表示「这个通道具备发文本的能力」，不表示「本次运行被允许发送」。

> **为什么不重启**：`EMO_ALLOW_SEND` 必须在 daemon 启动那一刻就在环境里，而**每次重启 daemon 都会让第 2 步的登录失效**（token 只在内存里；自动加入允许列表的登录者 id 和对话上下文也一起清掉）。所以开关只能在**扫码之前**设置，**不要用 `stop` + `check-stopped` 去「让它生效」**。
> 如果 `doctor` 显示 `wechat` 那行不是 `connected=true`，那说明登录已经失效了 —— 回第 2 步重新扫码，并且**不要再重启 daemon**。

**关于环境变量**：`emo` 拉起 daemon 时**继承你当前 shell 的环境**（它不会清空环境）。所以第 0 步的 `export` 必须在**执行 `emo` 的那个终端**里、并且**在第 0 步那两条 `stop` / `check-stopped` 之前**；换终端执行就无效。

> **发送开关生效与否，只能在 6c 里通过实际结果看出来。**
> 如果 6c 报 `policy_denied`（`channel or conversation is not permitted by policy`），**先怀疑发送开关，而不是先怀疑登录**。
> 发送开关没开时，报错和「目标不在允许列表」**完全一样**（同一条消息、同一个退出码 `3`），从错误文案上分不出来。
> 区分办法：**先不要重启 daemon**，用第 0 步那段 `export` 之后**没有再换过终端**这一条来判断；
> 如果你确认 export 是在执行 `emo` 的那个终端里做的、且是在第 2 步扫码**之前**做的，那开关就是开的，问题在允许列表或对话上下文；只有在**确认 export 没问题**之后，才按 6c 开头的说法去考虑重新扫码。

### 6c. 发第一次，拿一次性确认

**正文必须固定**，后面两次要用完全一样的正文（approval 绑定了正文长度和 SHA-256）：

```sh
BODY='emo 微信验收测试'
printf '%s' "$BODY" | emo --home "$EMO_HOME" send --channel wechat --to '<目标id>' --text-stdin
```

**应该看到**：一个 `approval_pending` 的 JSON，里面有 `approval_id` 和 `confirmation_code`，stderr 打印 `NOT SENT: explicit confirmation required...`。
**此刻还没有发出去**，这是设计如此：发送必须逐次、显式确认。
（这一步的退出码是 `3`，表示「只创建了 approval，没发出去」，不是失败。）

> **如果 6c 直接报 `policy_denied`（`channel or conversation is not permitted by policy`），按 6b 末尾那段判断：先怀疑发送开关，再怀疑登录。**
> 这一步的检查顺序是：**发送开关有没有开** → 目标在不在允许列表 → 目标有没有给 bot 发过消息（没有就是 `requested item was not found`）→ 登录还有效吗。开关没开和「登录失效」这两种情况的报错文案完全一样，从文案上分不出来，只能按上面这个顺序排查。
> **修法不是「再重启一次 daemon」** —— 那只会再作废一次登录。正确做法是：**不要重启**，按 6b 末尾那段先确认 export 没问题；确认没问题之后，再回第 2 步**重新扫码**，然后让 A 再发一条消息（重建上下文），再回到 6c。

### 6d. 带确认码重发（同一条命令，加上两个值）

> **前置：6d 要求安装的是含「CLI 确认发送只读一次 stdin」修复的那个版本。**
> 不含该修复的版本上，6c（只拿 approval）能跑通，但 6d 一定失败：CLI 在解析参数时把 stdin 读了两次（正文分支读一次，确认发送分支又读一次），第二次读到 EOF，于是报
> `emo: invalid_input: invalid input: --text-stdin requires a non-empty body on stdin`（退出码 `2`）。
> **这是已知的 CLI 缺陷，不是你的配置问题**，也不是扫码或允许列表出了问题 —— 别去改 `EMO_HOME`、允许列表或重新扫码。不含该修复的版本上，6d 这条命令请当成「还不可用」。
> 判断你在哪个版本：只要 6d 报上面这句 `--text-stdin requires a non-empty body on stdin`，就是这个缺陷；如果 6d 直接返回 `sent`，说明你的版本已经带上修复。

```sh
printf '%s' "$BODY" | emo --home "$EMO_HOME" send --channel wechat --to '<目标id>' --text-stdin \
  --approval-id '<approval_id>' --confirmation-code '<confirmation_code>'
```

**应该看到**：一个 `sent` 结果（JSON 里 `"status": "sent"`）。**目标号的手机上应该收到这条消息** —— 这就是「真实账号发出 → 客户端收到 → 显式授权后回复 → 对方收到」的闭环。

> 这一步在 2026-12-09 跑过一次真实出站，官方接口返回 `ret=0` 并给出官方 `message_id` 7536260470308028168（22 字节），emo 将其记为 `sent`（`sent` 是 emo 自己的状态映射，官方响应体里只有 `ret`/`errmsg`/`message_id`）。**但那一次没有拿到对方手机上的回执**，所以「真实账号发出 → 客户端收到 → 显式授权后回复 → 对方收到」这个完整闭环**至今未验证**。以上是「照着做会得到什么」的预期。完整记录见「已完成的真实收发记录」一节。

> approval 有效期 5 分钟。过期就重做 6c 拿新的。

**不对时怎么退**：

先说清楚这一步（6d）的错误怎么读：CLI 的失败行格式是 `emo: <错误码>: <说明>`。

在 6d 这条「已确认发送」的命令上，**daemon 只返回三种码**：`invalid_send_confirmation`、`send_confirmation_required`，以及一个兜底的 `send_failed`。**daemon 侧没有 `internal_error` 这个码** —— 是 CLI 把 `send_failed` 折叠成了 `internal_error` 显示给你。而 `send_failed` 携带的说明文字都带 **`channel operation failed: ` 前缀**。所以**按下面这张表匹配终端上的整行输出**，不要只看错误码：

| 终端实际输出 | 含义 | 该做什么 |
| --- | --- | --- |
| `emo: invalid_send_confirmation: send confirmation is invalid, expired, or already used` | approval 过期，或重发时正文和第一次不完全一样（approval 绑定了目标、正文长度和 SHA-256） | 重做 6c / 6d |
| `emo: internal_error: channel operation failed: delivery outcome is unknown; do not retry or reapprove automatically` | **已经发出去了**，但官方没给确定结果 | **不要重发**。先问对方有没有收到，再决定 |
| `emo: internal_error: channel operation failed: channel authorization was revoked or is unavailable; do not retry or reapprove automatically` | 官方撤销了这次授权（返回码 `-14` / `401` / `403`），emo 已经把 token 清零 | 停下报告，**不要重试** |
| `emo: internal_error: channel operation failed: channel or conversation is not permitted by policy` | **也可能是发送开关没开**（报错和「目标不在允许列表」完全一样），目标不在允许列表，**或者**登录已失效（扫码之后重启过 daemon） | 回 6c 开头那段「先怀疑发送开关，再怀疑登录」；不要靠再重启一次来修 |
| `emo: internal_error: channel operation failed: requested item was not found` | 该目标还没给 bot 发过消息（出站要用对方那条消息带来的上下文），或者刚才重新登录过 | 让对方再发一条 |
| 其余 `emo: internal_error: channel operation failed: ...` | 其他通道失败 | **按「结果未知」处理**：先问对方有没有收到，再决定要不要重发，**不要直接重跑 6d** |
| `emo: invalid_input: invalid input: --text-stdin requires a non-empty body on stdin` | 撞上了上面说的已知 CLI 缺陷（重复读 stdin），**不是**配置问题 | 别改配置、别重新扫码；换一个含该修复的版本 |

> **一条纪律**：除了表里明确写了「可以重发」的行，其余任何失败都**先问对方有没有收到**，再决定要不要重发。emo 会把「已发出但结果未知」写成 `delivery outcome is unknown`；但凡是**别的**说明文字，就按结果未知处理 —— 你无法从错误码区分「真的未知」和「普通失败」。
>
> **注意 6d 里看不到 `policy_denied` / `not_found` 这两个码**：在 6d 这条命令上，除了 approval 相关的两个码，其余失败一律折叠成同一个码（CLI 显示为 `internal_error`），区别只体现在说明文字里。那两个独立码是 **6c**（只拿 approval 那条）才有的 —— 如果你在 6c 上看到 `emo: policy_denied: ...` 或 `emo: not_found: ...`，按第 5 步和第 4 步的说明处理。

---

## 第 7 步：撤销与收尾

```sh
emo --home "$EMO_HOME" wechat logout
```

**应该看到**：`WeChat iLink session revoked and zeroized`。

---

## 第 8 步：确认「正文不落盘」

**这条保证真正的依据是什么**（不是一次 grep）：emo 的持久化存储 `emo-store` 只有一张 `task_facts` 表，列集合被一条**精确集合**的架构测试钉死（只允许 `id`、`message_id`、`source`、`conversation_id`、`sender_hash`、`direction`、`status`、`size`、`kind`、`occurred_at` 这几个引用元字段），并且另有架构测试禁止 schema 出现 `body` / `content` / `payload` / `text` / `plaintext` 这类内容列名。运行期收消息时写入的也只是 `Envelope` 的引用字段，**正文只进 daemon 的内存环**。

`emo doctor` 打印的 `no message persistence: PASS` 检查的是**数据库 schema 的形状**（恰好一张 `task_facts` 表、列集合恰好等于上面那组），**不是**「这次测试的正文没有落盘」的运行时证据。看 schema 形状就够确认「没有正文列可写」。

跑一下 doctor 看一眼：

```sh
emo --home "$EMO_HOME" doctor
```

**应该看到**：no message persistence 检查是 `PASS`。

再顺手做一次目视核对：把上面测试用的那句正文在 `$EMO_HOME` 里 grep 一遍：

```sh
grep -rIl 'emo 微信验收测试' "$EMO_HOME" 2>/dev/null || echo 'not persisted'
```

**应该看到**：`not persisted`（`-I` 会跳过二进制文件，`-l` 只列文件名）。
- 如果列出了某个文件名：说明有**纯文本**文件里出现了这句话 —— 停下报告。
- 如果什么都没输出、连 `not persisted` 都没有：说明 `grep` 自己出错了（比如目录不存在）。跑一次 `grep -rIl 'emo 微信验收测试' "$EMO_HOME"`（不加 `||`）看它的退出码和报错，再决定。

> **为什么加 `-I`**：`$EMO_HOME` 下面有 `facts.db`（SQLite 数据库）和它的 WAL/SHM 边车文件。用**普通** `grep -r` 搜它们时，`grep` 会判定那是二进制，打印一行 `Binary file ... matches` 并且**返回 0** —— 于是上面那个 `|| echo 'not persisted'` **不会执行**，你看到的是「Binary file ... matches」而不是 `not persisted`，很容易误以为正文落盘了。`-I` 让 `grep` 直接跳过二进制文件，正是为了消掉这个歧义。**看到 `Binary file ... matches` 不等于正文落盘** —— 那只是 SQLite 文件是二进制。

> 注意这条 grep 的**证明力有限**：它只查 `$EMO_HOME`，验证的是「持久化目录里没有正文」，不是「整台机器上没有正文」。正文本来就不进 `facts.db`（那里只写引用元字段），所以搜不到是**必然**的 —— 这是一次目视核对，不是一道独立验收关卡。

---

## 验收判定

全部满足才算通过（缺一不可）：

- [ ] 第 0 步的环境变量（`EMO_WECHAT_ILINK=1` + `EMO_ALLOW_SEND=1`）在**扫码之前**就已 export，且 daemon 用这组变量重启过
- [ ] 第 2 步扫码成功，终端显示 `connected; the session is held in daemon memory only`，退出码 0
- [ ] 第 3 步 `emo doctor` 里 `wechat` 是 `readiness=live_verified`
- [ ] 第 4 步 **A 和 B 发出**的消息都被 `emo recv` 收到
- [ ] 第 6 步 6c 拿到 `approval_pending`，6d 显式确认后发出，**目标号手机上收到**（6d 要求装的是含「CLI 确认发送只读一次 stdin」修复的版本，见第 6 步的前置说明；不含该修复的版本上这一步无法完成）
- [ ] 第 7 步 logout 成功
- [ ] 第 8 步 `doctor` 的不落盘检查 PASS（这是 schema 形状断言；正文不落盘的依据是 `emo-store` 的列白名单架构测试 + 运行期只写引用元字段，不是这次 grep）
- [ ] **从第 2 步扫码成功到第 7 步 logout 之间，没有再执行过 `emo-daemon stop`、也没有 kill 过 daemon 进程**（否则登录失效，6c 会报「不在允许列表」）

任一项没通过，就**不要**把这一版当成「微信真实收发已验证」。这一版的发布说明会照实写「含扫码登录，但未做真实双号往返验证」。

---

## 已完成的真实收发记录（2026-12-09）

下面是本清单被真实执行过的记录。**它证明入站与出站各发生过一次，不证明清单跑完，也不证明往返闭环成立** —— 出站那一次没有拿到对方手机上的回执，而且只涉及一个账号。

两次扫码登录是**两次独立的会话**，但**同一条对话**（`conversation_id` 相同）。第一次会话入站 2 条，第二次会话入站 1 条**并在该会话内出站 1 条**（出站所需的 context token 来自该会话内的那条入站）；合计入站 3 条、出站 1 条，但**分属两次独立会话**。

**只涉及一个账号的证据**：这四行 `task_facts` 的 `sender_hash` 全部相同，值是 `8aa73cd7cefad4fba64ddd9003123ac5850566d8f0a8df4f6b313a21222fc296`，恰好等于 `sha256("o9cq80w6HNheOfeGCHM2arsl5Izk@im.wechat")`。这四行的 `sender_hash` 并不是同一种东西：**入站那三行**是 **per-sender** 的 `sha256(from_user_id)`（`crates/emo-core/src/lib.rs:390`），不是按会话算的哈希；**出站那一行**按 store 的实现写的是 `sha256(conversation_id)`（`crates/emo-store/src/lib.rs:175`）。四行之所以全同，是因为本次入站时 `from_user_id` 与 `conversation_id` 恰好取的是同一个值（`crates/emo-channel-wechat-ilink/src/channel.rs:922` 两者都传 `&sender`），而那条出站也落在同一个 conversation 上。因此**入站那三行上同一个 `sender_hash` 只能说明同一个 `from_user_id`**。清单第 4 步要求的「A 和 B 各发一条」**没有执行过** —— 没有第二个账号参与。

**第一次会话**（扫码后确实建立了可用会话 —— 随后的两条真实入站即为佐证；本次扫码是否走到官方 `need_verifycode` 路径未留存原始响应）：

| 方向 | 状态 | message_id | 正文大小 | conversation_id |
| --- | --- | --- | --- | --- |
| inbound | received | 7536111396042200456 | 12 | `o9cq80w6HNheOfeGCHM2arsl5Izk@im.wechat` |
| inbound | received | 7536111603018567048 | 12 | `o9cq80w6HNheOfeGCHM2arsl5Izk@im.wechat` |

**第二次会话**（主人显式逐次授权：approval + confirmation code）：

| 方向 | 状态 | message_id | 正文大小 | conversation_id |
| --- | --- | --- | --- | --- |
| inbound | received | 7536259941147996936 | 6 | `o9cq80w6HNheOfeGCHM2arsl5Izk@im.wechat` |
| outbound | sent | 7536260470308028168 | 22 | `o9cq80w6HNheOfeGCHM2arsl5Izk@im.wechat` |

daemon 侧那一行出站记录：

```
sent outbound message after explicit confirmation channel=wechat conversation_id=o9cq80w6HNheOfeGCHM2arsl5Izk@im.wechat message_id=7536260470308028168 size=22
```

正文没有落盘：落盘检查是拿原始正文逐字比对确认的，`emo-store` 只有 10 个元数据列，没有任何内容列。

**这份记录没有证明的**：

- 完整往返闭环 —— 那条出站**没有**对方的回执。官方接口返回 `ret=0` 并给出官方 `message_id`，emo 将其记为 `sent`；`sent` 不等于对方已收到。
- 按人收发 —— 官方 iLink 绑定的是**一个 bot 身份**；它读不到主人的其它个人聊天，也不能以主人身份给任意联系人发消息。官方唯一能「按人」的路线是微信客服（kf），需要企业主体，本版未实现。
- **闭环所需的对方回信没有发生** —— 第二次会话在**同一次扫码登录内**确实完成了「入站 → 出站」这一段（入站 `7536259941147996936`，出站 `7536260470308028168`；按 store 的 `occurred_at` 相隔 **126.09 秒** —— daemon 日志那两行相隔 124.63 秒，因为日志写于落库之后，量的是记录时刻而非事件时刻），但对方没有回信，所以「真实账号发出 → 客户端收到 → 显式授权后回复 → 对方收到」这个闭环**至今未验证**。
- 双账号往返 —— 四行记录的 `sender_hash` 全同（入站三行是 per-sender 的 `sha256(from_user_id)`，出站那一行按 store 的实现是 `sha256(conversation_id)`；而入站时 `from_user_id` 与 `conversation_id` 取的是同一个值，出站也落在同一个 conversation 上），**只有一个账号参与**；清单第 4 步的「A 和 B 各发一条」没有执行过。

**这份记录也没有证明**第 7 步（logout）与第 8 步（不落盘 grep）在同一次会话里跑完过。

---

## 常见失败与含义

| 现象 | 含义 |
| --- | --- |
| `WeChat iLink is not enabled; set EMO_WECHAT_ILINK=1 and restart the daemon` | daemon 没加载 wechat 通道，`EMO_WECHAT_ILINK=1` 没传进去 |
| `QR code expired` / `login window elapsed` | 8 分钟登录窗口或官方二维码过期，重跑 `emo wechat login` |
| `too many wrong numbers` | 手机上显示的数字输错多次，等官方恢复 |
| `this bot is already bound elsewhere` | 这个 bot 绑在别处，emo 拿不到凭据 |
| `login confirmed for a non-official host` / `unrecognized login status` | 官方返回了非官方 baseurl，或 beta 协议变了；停下报告 |
| `channel or conversation is not permitted by policy` | **也可能是发送开关没开**（`EMO_ALLOW_SEND` 没在执行 `emo` 的那个终端里、或者在扫码之后才 export）—— 这一种和「登录失效」的报错完全相同，**先按 6b 末尾那段判断开关，再考虑重新扫码**。其次才是登录已经失效（扫码之后重启过 daemon）：内存里的 token、自动加入允许列表的登录者 id、对话上下文一起被清掉了，于是目标「看起来」不在允许列表里。**正确处置：不要重启 daemon**，回第 2 步**重新扫码**，再让 A 发一条消息，然后重做 6c/6d。最后才是目标 id 真的不对（见第 5 步的两个 id）。在 **6c** 上你看到的是独立错误码 `emo: policy_denied: ...`（退出码 `3`）；在 **6d** 上，同一个原因会以 `emo: internal_error: channel operation failed: channel or conversation is not permitted by policy` 的形式出现 |
| 6d 报 `--text-stdin requires a non-empty body on stdin` | 已知 CLI 缺陷：确认发送分支重复读取 stdin。不含该修复的版本上 6d 一定失败，**不是配置问题**；换一个含该修复的版本 |
| 出站 `requested item was not found` | 目标没先给 bot 发过消息，或重新登录后上下文被清了 |
| `send confirmation is invalid, expired, or already used` | approval 过期，或重发时正文和第一次不完全一样 → 重做 6c/6d |
| `channel authorization was revoked` | 官方撤销了授权（`-14` / `401` / `403`），emo 已把 token 清零；停下报告 |
| 收不到消息 | 那个号不是在跟 bot 聊天；或该条不满足 direct + 单条 text（含空正文、超大正文） |
| `delivery outcome is unknown` | 已经发出但官方没给确定结果，**不要重发** |
| 其他 `channel operation failed: ...` | 结果未知：先问对方有没有收到，再决定要不要重发 |

## 不要做的事

- 不要把 token、手机验证码、任何凭据发到聊天里、issue、PR 或日志。
- 不要为了「让它跑通」去开公网入口、用中继、或改用桌面 AX 自动化。
- 不要在正文里放真实敏感信息来「顺便测一下」——正文不落盘，但退出码和失败信息里也可能带出片段，所以别指望第 8 步那条 grep 能替你把关。
