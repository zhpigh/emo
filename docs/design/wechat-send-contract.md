# 微信显式目标发送共享接口设计

本文记录个人微信 `wechat` 的共享显式发送设计。#57 已合入，契约继续由合成用例覆盖；下文的发送参数不代表当前原生能力。个人微信 4.2.1 本版仅支持[结构检测](../subsystems/emo-channel-wechat-desktop.md)，暂停列会话、读、收、发。企业微信 `wecom` 是独立的官方渠道，不受此设计影响。

## 范围与结论

当前 `origin/master` 已有发送入口，但存在三个缺口：

- 调用方只传 `conversation_id`，没有传“调用方显式指定的显示名”，无法对同名会话 fail closed。
- `DesktopConnector::send_text_verified` 只接收目标 ID，不接收显示名，不能做 ID 与显示名的交叉核对。
- 发送结果以“草稿清空”为成功条件；草稿被系统清空不等于新出站消息已经出现。

补齐这些缺口需要同时修改五个 hub 文件：`emo-daemon` 的 IPC 和服务端、`emo-cli`、`emo-mcp`、`emo-core`。集成批次合入 master 后，候选分支已完成这些修改并通过分支限定的托管 fixture；是否合入由协调者决定。

## 1. IPC `SendMessage`

文件：`crates/emo-daemon/src/ipc.rs`，当前 `Command::SendMessage`（约第 27-33 行）。

新增独立字段 `desktop_target_label: Option<String>`。命名明确限定为桌面渠道的、由调用方显式给定的显示名，不是通用消息正文，也不是目标 ID。类型采用 `Option<String>`：非桌面渠道保持缺省；微信文本发送缺省时由 daemon 拒绝。附件路径仍不支持微信，字段不参与文件发送。

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    // ... 其他变体不变 ...
    SendMessage {
        channel: String,
        conversation_id: String,
        body_base64: String,
        file_name: Option<String>,
        reply_to: Option<String>,
        /// 仅用于显式确认桌面目标；不是消息正文，不写入消息存储。
        #[serde(default)]
        desktop_target_label: Option<String>,
    },
}
```

不能把显示名拼进 `conversation_id`。`conversation_id` 会经 `SentRef` 传给 daemon 的 `record_outbound` 并被保存，也会在响应与日志中出现；把联系人或群名塞进去会形成客户端消息内容的持久化。显示名属于 UI 文本，必须保持为独立、仅在发送时使用的内存字段。`target_id` 当前是由显示名与 AX identity 派生出的稳定哈希，也应继续只作为不透明标识，不回填为显示名。

`Command` 当前派生 `Debug`。新增的字符串字段若非 `None`，理论上会进入调试输出。实现时应在构造时做长度与字符白名单校验，并且禁止对包含该字段的请求或 IPC payload 使用 `Debug`/`Display` 输出；daemon 侧只记录渠道、目标 ID 与稳定 reason code。

## 2. 调用方怎么给

### 2.1 CLI

文件：`crates/emo-cli/src/main.rs`，当前 `SendArgs`（约第 139-151 行）与命令构造处（约第 336-343 行）。

新增可选参数 `--desktop-target-label`：

```rust
#[derive(Debug, Args)]
struct SendArgs {
    #[arg(long)]
    channel: String,
    #[arg(long = "to")]
    conversation_id: String,
    #[arg(long, conflicts_with = "file")]
    text: Option<String>,
    #[arg(long, conflicts_with = "text")]
    file: Option<PathBuf>,
    #[arg(long)]
    reply_to: Option<String>,
    /// 微信文本发送必填；其他渠道可省略。
    #[arg(long)]
    desktop_target_label: Option<String>,
}
```

构造 IPC 请求时透传 `desktop_target_label: args.desktop_target_label`。校验主体放在 daemon；CLI 只做与 MCP 相同的轻量本地预检：trimming 后为空则在启动或连接 daemon 之前直接报错，其他渠道传了该参数时忽略，保持原有调用方式不变。

理由：若把该参数设为全局必填，所有非桌面调用都会破坏；若是可选但 daemon 对微信缺失时接受，则不满足 fail closed。CLI 的参数可选、daemon 按渠道强制的组合满足两者。

### 2.2 MCP

文件：`crates/emo-mcp/src/lib.rs`，`tools/list` 中 `send_message` 的 schema（约第 157-172 行）及 `call_tool` 的 `"send_message"` 分支（约第 258-320 行）。

工具参数新增 `desktop_target_label`，可选，并把 `wechat` 文本发送的场景写入工具描述：该场景必须同时提供 `conversation_id` 与 `desktop_target_label`。`required` 数组不增加该字段，其他渠道的 schema 与行为保持不变。

```json
"desktop_target_label": {
  "type": "string",
  "description": "Required for wechat text sends. Exact display name of an explicitly chosen visible conversation. It is not stored and must not include message content."
}
```

调用方处理草案：

```rust
let desktop_target_label = optional_string(&arguments, "desktop_target_label")?;
if let Some(label) = desktop_target_label.as_deref() {
    if label.trim().is_empty() {
        return Err("desktop_target_label must not be empty when provided".into());
    }
}
// ... 原 text/file_path 处理不变 ...
client.request(Command::SendMessage {
    channel,
    conversation_id,
    body_base64,
    file_name,
    reply_to,
    desktop_target_label,
}).await
```

可选参数仍由 daemon 按渠道强制；不能只在工具 schema 中写“必填”而在 daemon 侧放行缺省请求。其他渠道传了非空该字段时忽略，避免破坏已有 MCP 调用方。

## 3. daemon 怎么分发

文件：`crates/emo-daemon/src/server.rs`，`Command::SendMessage` 分支（约第 742-757 行）与 `async fn send_message`（约第 964-1007 行）。

命令分支把新字段透传给 `send_message(..., desktop_target_label.as_deref())`，不要提前记录或序列化到日志。错误响应继续只使用现有 `desktop_{state}_{reason}` 或 `send_failed` 风格，error code 只含新增的稳定 reason code。

`send_message` 的关键分支如下；省略号表示与现有实现一致的策略检查、预算检查、UTF-8 校验、保存失败记录等逻辑。

```rust
async fn send_message(
    shared: &Shared,
    channel_id: &str,
    conversation_id: &str,
    body_base64: &str,
    file_name: Option<&str>,
    reply_to: Option<&str>,
    desktop_target_label: Option<&str>,
) -> EmoResult<SentRef> {
    // ... 现有解码、大小/policy/budget/channel 查找不变 ...

    // 微信的附件默认关闭，不进入任何文件发送路径。
    if channel_id == "wechat" && file_name.is_some() {
        return Err(EmoError::DesktopUnsupported);
    }

    if channel_id == "wechat" {
        let Some(label) = desktop_target_label.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(EmoError::Desktop {
                state: DesktopConnectorState::Error,
                reason: DesktopReasonCode::ExplicitTargetLabelRequired,
            });
        };
        // 校验 label：仅允许可打印文本、去除控制字符、长度上限；
        // 不把正文或 label 拼进任何错误文本。
        validate_desktop_target_label(label)?;

        let desktop = channel.desktop_connector().ok_or_else(|| {
            EmoError::Desktop {
                state: DesktopConnectorState::Error,
                reason: DesktopReasonCode::UnsupportedHost,
            }
        })?;
        let status = desktop.status();
        if status.state != DesktopConnectorState::Ready {
            return Err(DesktopFailure::error(status.state, status.reason));
        }
        let result = tokio::task::spawn_blocking(move || {
            desktop.send_text_verified(conversation_id, label, &body)
        })
        .await
        .map_err(|_| DesktopFailure::error(
            DesktopConnectorState::Error,
            DesktopReasonCode::InternalError,
        ))?;
        return result.map_err(EmoError::from);
    }

    // ... 其他渠道继续原样调用 ChannelSender::send_text / send_file ...
}
```

Fail-closed 分支：

- `channel_id == "wechat"` 且 `file_name.is_some()`：拒绝，返回 `DesktopUnsupported`。
- 缺省、空或校验不通过的 `desktop_target_label`：拒绝，返回稳定 reason code。
- 渠道没有 `desktop_connector()`：拒绝，不退回通用 `ChannelSender::send_text`。
- `status.state != Ready`：拒绝，返回原状态与原 reason code；`locked`、`app_not_running`、`needs_permission`、`unsupported_version` 一律不得进入 AX 写入。
- 其他渠道不传该字段时完全保持现有路径；传了也忽略，不进入桌面分支。

`SentRef.conversation_id` 继续保存 `conversation_id`，不保存显示名。`message_id` 继续由进程内非内容派生值生成，不提交正文哈希。

### 3.1 daemon 侧显示名校验（已接入 `send_message`）

`crates/emo-daemon/src/server.rs` 在 `send_message` 旁边实现并调用 `normalize_desktop_target_label`：

- 字符检查在 `trim` **之前**执行：位于首尾边界的不可见/双向/行段分隔字符同样拒绝，不会被 `trim` 静默删除；只有普通 Unicode 首尾空白（包括 U+3000 全角空格）会被裁剪；
- 缺失、空串和纯空白（含控制空白与 U+3000）统一返回 `ExplicitTargetLabelRequired`，不区分成两个码；
- 裁剪后最多 256 个字符且最多 1024 字节；
- 拒绝 Cc 控制字符；
- 明确拒绝以下不可见/双向/分隔字符：U+00AD、U+061C、U+180E、U+200B–U+200F、U+2028、U+2029、U+202A–U+202E、U+2060–U+2064、U+2066–U+206F、U+FEFF、U+FFF9–U+FFFB；
- 保留有效中文、字母、普通空格和常见可见标点；不做大小写折叠、宽度折叠、Unicode 规范化、前缀或子串匹配；
- 返回 `EmoError::InvalidInput`，错误文本只写字段名与规则，不回显显示名。

`Command::SendMessage` 已携带 `desktop_target_label`，`send_message` 在微信分支上调用该校验；附件、缺失标签和非 ready 状态都在进入 AX 前 fail closed，缺失标签返回稳定的 `ExplicitTargetLabelRequired`：

```rust
if channel_id == "wechat" {
    if file_name.is_some() {
        return Err(EmoError::DesktopUnsupported);
    }
    let Some(raw_label) = desktop_target_label else {
        return Err(DesktopFailure::error(
            DesktopConnectorState::Error,
            DesktopReasonCode::ExplicitTargetLabelRequired,
        ));
    };
    let target_label = normalize_desktop_target_label(raw_label)?;
    return send_desktop_verified(shared, conversation_id, target_label, body).await;
}
```

## 4. core trait 与 reason code

文件：`crates/emo-core/src/lib.rs`。

### 4.1 `DesktopReasonCode`（约第 401-423 行）

新增两个变体，分别覆盖“找不到”和“多义”，避免把它们折叠成 `SendTargetNotAllowed`（该码表示 allowlist 拒绝）：

```rust
pub enum DesktopReasonCode {
    // ... 现有变体不变 ...
    /// 调用方给出的显示名在可见会话列表中匹配到 0 个会话。
    DesktopTargetNotFound,
    /// 调用方给出的显示名在可见会话列表中匹配到 2 个及以上会话。
    DesktopTargetAmbiguous,
    /// 微信文本发送缺少显式显示名。
    ExplicitTargetLabelRequired,
    /// 发送后未观察到新的出站消息气泡。
    SendConfirmationMissing,
    // ... 现有变体不变 ...
}
```

`DesktopReasonCode::code()` 与 `from_code()` 两处映射也要同步加入：`desktop_target_not_found`、`desktop_target_ambiguous`、`explicit_target_label_required`、`send_confirmation_missing`。这些 code 只描述判定结果，不包含名称或正文。

### 4.2 `DesktopConnector::send_text_verified`（约第 605-615 行）

把显示名作为独立参数加入，其他 trait 方法不变：

```rust
pub trait DesktopConnector: Send + Sync {
    fn id(&self) -> &str;
    fn status(&self) -> DesktopStatus;
    fn list_visible_conversations(&self) -> Result<Vec<DesktopConversation>, DesktopFailure>;
    fn read_visible_conversation(&self) -> Result<DesktopConversationView, DesktopFailure>;

    /// 只发送到一个由调用方显式指定、且已完成唯一性交叉核对的会话。
    /// `target_id` 是不透明会话标识，`target_label` 是调用方给出的显示名；
    /// `text` 只在内存中存在。
    fn send_text_verified(
        &self,
        target_id: &str,
        target_label: &str,
        text: &SecretBytes,
    ) -> Result<SentRef, DesktopFailure>;
}
```

不把它合并进 `ChannelSender::send_text`：`ChannelSender` 服务于所有渠道，且其目标约定是各渠道自己的 opaque id；桌面渠道需要额外显示名参数。微信实现原有的 `ChannelSender::send_text` 可保留为拒绝（要求走显式桌面路径）或转为调用带标签版本；设计上推荐直接拒绝无标签调用，避免绕过唯一性检查。

## 5. 显示名判重与交叉核对

文件：`crates/emo-channel-wechat-desktop/src/channel.rs` 中的 `send_text_verified` 实现（约第 459 行起）。判重只使用 `list_visible_conversations()` 的返回，不读取选中会话来“猜”目标。

显示名比较采用精确、逐字符相等；先对调用方给的显示名做 trimming 和字符校验，对 AX 返回的 `DesktopConversation.label` 只做同样的规范化，不做模糊匹配、子串匹配、前缀匹配、大小写折叠或排序取第一个。label 为 `None` 的可见会话不参与匹配。判定顺序先解析显示名在可见列表中的唯一匹配，再核对 active 会话：因此调用方标签在真实 Ready 观察中不存在时，稳定返回 `DesktopTargetNotFound`。**unknown-label 优先于 mismatch**：只要调用方标签在可见列表中匹配 0 个会话，即使当前 active 会话也不是调用方 `conversation_id`，也返回 `DesktopTargetNotFound`，而不是 `ActiveTargetMismatch`；只有标签唯一存在但 ID 不符时才返回 `ActiveTargetMismatch`。

完整判定表：

| 条件 | 结果 |
| --- | --- |
| 状态不是 `Ready` | 拒绝，使用当前状态与 reason code，不进入 AX 写入 |
| `target_label` 为空或校验失败 | 拒绝，`ExplicitTargetLabelRequired` |
| 精确匹配 0 个可见会话 | 拒绝，`DesktopTargetNotFound` |
| 精确匹配 2 个及以上可见会话 | 拒绝，`DesktopTargetAmbiguous`；即使其中一个 ID 等于传入 ID 也不放行 |
| 精确匹配 1 个，但其 `target_id` 与调用方 `conversation_id` 不相等 | 拒绝，`ActiveTargetMismatch` |
| 精确匹配 1 个，ID 相等 | 通过；进入现有 allowlist、ready、active target identity、draft 与 send control 检查后才写入 |
| 目标通过 allowlist 检查但当前 active 会话不是该 ID | 拒绝，`ActiveTargetMismatch`，绝不切换会话去发送 |
| 目标缺少稳定 AX identity | 拒绝，`UnstableTargetIdentity`；显示名可伪造，不能单独作为身份 |

为了避免 TOCTOU，初始判定后，在 `set_draft` 与 `click_send` 各自的 AX 快照里仍要重新验证 active 会话 ID、稳定 identity、显示名唯一性和草稿完全一致；任一变化立即 fail closed。

## 6. 发送后确认

文件：`crates/emo-channel-wechat-desktop/src/channel.rs`，`send_verified` 的确认循环。

观察对象：`UiObservation.active.messages`，即 `VisibleConversation.messages: Vec<SecretBytes>`；它是 AX 观察窗口中的内存消息正文列表，不写盘。AX 当前不暴露带类型的“出站/入站”标记，所以本地确认采用保守的追加式尾部差异，而不是依赖 `VisibleMessages::ids_for` 的 `is_new` 语义；后者会与 inbound 事件泵共享状态，确认过程不能依赖它。

确认步骤：

1. 在调用 `click_send` 前，复制当前 `active.messages` 作为 baseline，并确认草稿与正文逐字节相等。
2. `click_send` 后每 100 ms 观察一次；每次仍要求状态 `Ready`、active 目标 ID 不变、唯一性仍成立。
3. 比较新的 `active.messages` 与 baseline：只有“前缀逐字节不变、长度恰好增加 1、最后一条正文与本次正文逐字节相等”才算是新的出站证据。
4. 草稿必须为空，且上述尾部差异成立，才返回 `SentRef`；只看草稿清空、只看消息数增加、或正文不完全相同都不算成功。
5. 若出现 reorder、旧消息被丢弃、一次出现多条新消息、正文不符，返回 `SendConfirmationMissing`；不得把“草稿清空”当作成功，也不得自动重试。
6. 返回的 `message_id` 继续用非内容派生的 `desktop-<nonce>-<serial>`，不提交正文哈希。

等待窗口：沿用现有 `SEND_SETTLE_ATTEMPTS = 25` 与 100 ms 间隔，即最多约 2.5 秒。超时返回 `SendConfirmationMissing`，表示“无法确认”而不是“确认未发送”，不得自动重试，避免第二次发送。清理草稿保持现有 best-effort 语义：只在 active 目标仍匹配时清理，不覆盖用户切换到其他会话后的草稿。

拒绝与“未确认”必须分开理解：`click_send` 之前的拒绝（状态非 Ready、显示名空/多义/不一致、allowlist、identity、draft、send control）没有按下发送，保留各自的原因码；`click_send` 之后的任何失败（失焦、目标切换、状态变化、气泡缺失/错误/多条、超时）统一返回 `SendConfirmationMissing`，只表示无法确认，不保证消息未发送，调用方不得据此自动重试。`SendConfirmationMissing` 与 `DeliveryOutcomeUnknown` 一样不得写成 `Failed` 任务事实：那会把“可能已发送”误报成“发送失败”并诱发重复发送；daemon 只返回该稳定码，不记录 Sent 或 Failed 事实。该原因码已在当前分支的 `emo-core` 中实现，所有点击后失败路径也已改用它。

本地已实现入口为 `WeChatDesktopChannel::send_text_verified_explicit(target_id, target_label, body)`，不依赖共享 CLI/daemon 接口；现有 `ChannelSender::send_text` 与 `DesktopConnector::send_text_verified` 也复用同一确认路径，前者用 active label 做唯一性检查，并继续先执行原有的 per-target allowlist 授权检查。共享 IPC/trait 接线已按第 1-4 节完成：CLI、MCP 和 daemon 都能把显式标签送到该入口。真实微信账号、AX 和锁屏宿主的实机行为仍未验证。

## 7. 正文与显示名的不落盘约束

- `desktop_target_label` 只是内存中的 `Option<String>`，不进入 `conversation_id`、`SentRef`、`Envelope`、`MessageView`、审计事实或 store。daemon 保存的仍是 opaque `conversation_id` 和非内容派生的 `message_id`。
- IPC payload 含 base64 正文；现有 `Command` 的 `Debug` 派生只用于内部，新增实现不得在非测试日志里打印整个 `Command`、`SendMessage` 或 payload。CLI/MCP 的本地校验错误只返回字段名与规则，不回显值。
- 新增的四个 reason code 和所有新增错误分支只能返回 `DesktopFailure { state, reason }`，不得拼接 label 或正文到错误字符串。目标不存在、多义、ID 不一致都只暴露稳定 code。
- AX 观察中的 label 与消息正文只驻留 `UiObservation` / `VisibleConversation` / `VisibleMessages`。`Debug` 实现继续只输出长度、消息数量等元数据；不新增会序列化这些值的结构体。
- 成功确认时只在内存里比较 `SecretBytes::as_bytes()`，不写日志、不写诊断、不把正文哈希写入 message id。测试 fixture 使用合成文本，断言只检查 reason code、计数和 ID，不把正文写入测试产物。

## 8. 兼容性

旧调用方不给 `desktop_target_label` 时：

- 非微信渠道：继续按原 `conversation_id` 和正文发送，行为完全不变。
- 微信文本发送：拒绝，返回 `ExplicitTargetLabelRequired`；不回退到“当前选中会话”或“最像的会话”，也不回退到旧的“草稿清空即成功”路径。
- 微信文件发送：拒绝，`DesktopUnsupported`，附件默认关闭。

该结论符合 fail closed：缺失显式目标确认时看不到唯一目标，也看不到成功气泡，不能宣称发送成功。

## 9. 批次落地后的实施顺序与验证

候选分支按下列顺序完成实现：先改 `emo-core` 的 trait 和 reason code；再改 IPC/CLI/MCP 参数透传；再改 daemon 分发；最后改微信 crate 内的精确匹配、气泡确认和离线 fixture。离线测试至少覆盖：唯一目标成功、同名多义拒绝、状态非 ready 拒绝、目标不存在拒绝，并补上 ID 与显示名不一致、气泡超时、旧调用方缺 label 的拒绝测试。

本设计本身未验证真实微信账号在隔离宿主上的实机发送；本地 GUI 自动化、真实平台调用和真实账号发送都不在本次范围内。
