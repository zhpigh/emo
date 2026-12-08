# 接入协议 v1：新增渠道与 Harness 只写插件

本文定义 emo 的 **plugin-contract-v1（下称契约 v1）** 验收口径：新人照此实现并打包一个独立插件后，应能新增渠道或 Harness，而不改核心业务代码。本文只描述契约与测试口径，不替代现有实现文档。

## 0. 评审基线与状态边界（B4）

本文不把候选分支说成已经合入的主线，也不把文档核对说成端到端验收。核对基线如下：

| 基线 | 标识 | 本文如何使用 |
| --- | --- | --- |
| `master` | `340ea10693163a6fbcde23fc9c8141fd5aed4236` | 评审时的主线状态。**没有** `emo-plugin-host` 运行时插件宿主。 |
| 冻结候选 | PR #28 head `6efdf6e5e79c60d246c7eac6bac624ae7088c7d9` | 只用于核对候选实现与协议。该 head **不是** `master` 的祖先，不能写成“master 已实现”。 |
| 本文 | PR #49 上的文档 | 只修订本文件，不修改 #28 或 #51 的文件，不声称宿主已合入。 |

因此本文有两种状态标签：

- **候选已实现**：只在 `6efdf6e5` 的代码/测试中为真；`master` 上可能不存在或语义不同。
- **`[尚未实现]`**：候选与 `master` 都未提供，或只有不可执行的规划元数据，不能作为已接入能力。

基线可检验的正反例（只读）：

```sh
# 候选不是 master 祖先：预期退出码非 0
git merge-base --is-ancestor 6efdf6e5e79c60d246c7eac6bac624ae7088c7d9 340ea10693163a6fbcde23fc9c8141fd5aed4236

# master 没有插件宿主：预期 path 不存在
git cat-file -e 340ea10693163a6fbcde23fc9c8141fd5aed4236:crates/emo-plugin-host/src/lib.rs

# 候选有插件宿主：预期 path 存在
git cat-file -e 6efdf6e5e79c60d246c7eac6bac624ae7088c7d9:crates/emo-plugin-host/src/lib.rs
```

| 行为 | `master` `340ea106` | 冻结候选 `6efdf6e5` |
| --- | --- | --- |
| 运行时渠道插件宿主 | 无 | 有 `emo-plugin-host` 与 `PluginChannel` |
| daemon 静态链接渠道适配器 | 有 | 无；只通过插件宿主装载 |
| `Policy::default().allow_send` | `true` | `false` |
| `EMO_ALLOW_SEND` 未设置时 | `true` | `false` |
| Harness runtime plugin | 无 | 有 Codex 专用 overlay（本分支已泛化为按 adapter id 匹配） |
| 13 字段 Harness descriptor 文件 | 有，但只是规划元数据 | 有；仍不是通用可执行插件 |

## 0.1 先说结论：契约还没有达到“只写插件”

- **候选已实现**：`6efdf6e5` 中，plugin-backed 渠道（Feishu、WeCom）通过插件宿主装载；`emo-daemon` 不静态链接这两个渠道的适配器，其余 base 渠道按 ADR 0015 迁移期保留 host-native 装载；CLI/daemon 通过本地 IPC 使用 channel；Harness 插件可返回声明式 plan，由 CLI 做路径授权、符号链接边界检查和事务写入。以上都不是 `master` 的现状。
- **还没有做到**：新增一个渠道仍要手改 onboarding 的静态 `CHANNELS` 表、字段校验分支、plugin-backed adapter 警示表、默认 profile、文档索引等；新增一个普通文件型 Harness 仍要手改 `emo-harness` 的注册表、`Format` 枚举、`render`/`capability` 分支和 CLI `harness show` 的格式说明。
- **协议外条款**：附件的收发/下载、`install_args`/`remove_args` 连接器命令插件化、邮件两阶段草稿/审批、动态凭据名、OS 级沙箱，当前 v1 不支持，不能宣称支持。
- 因此本文一部分是 **候选 v1 约束**，一部分是 **v1 必须补齐的契约目标**。凡未实现之处均在文中明确标注 `[尚未实现]`。

## 1. 渠道契约

### 1.1 插件要实现什么

渠道插件是独立可执行文件，包布局固定：

```text
<plugin-id>/
  plugin.json
  bin/<executable>
```

宿主只接受显式本地目录安装到 `$EMO_HOME/plugins/<plugin-id>/`，目录名必须与 manifest `id` 一致；安装后默认禁用，必须 `emo plugin enable <id>`。没有注册表、下载器、安装钩子或 manifest 驱动的任意命令执行。该流程只在冻结候选 `6efdf6e5` 中实现，`master` 没有这套运行时宿主，不能写成主线已具备。

插件进程与 emo 之间使用 UTF-8 JSON 行协议；每帧含换行最多 2 MiB；stderr 不进入宿主；stdout 只能写协议帧，不能写日志。请求/响应的 `protocol_version` 必须匹配并回显；channel 可用 v1 或 v2，Harness 只允许 v1。`error_code` 必须与 `ok` 一致：`ok=true` 时 `error_code=null`，非 null 视为失败，即使 `ok=true` 也按失败生命周期处理。

一个 channel 插件必须实现：

| 方法 | 参数 | v1 结果 | v2 结果 | 失败语义 |
| --- | --- | --- | --- | --- |
| `channel.next_event` | `{"wait_ms": 1000}` | `null`，或 `{"envelope": {...}, "body_base64": "..."}` | `{"connected": boolean, "event": null}`，或 `{"connected": true, "event": {...}}` | 非连接失败消耗有界重试预算；`connect_failed` 只能置为非连接 |
| `channel.send_text` | `{"conversation_id": "...", "text_base64": "...", "reply_to": null}` | 序列化 `SentRef` | 同 v1 | 能力未声明、策略未授权、附件操作都必须拒绝 |
| `shutdown` | `null` | `null` 后退出 | 同 v1 | 正常关闭后清连接状态 |

底层 Rust trait 仍然是 `emo_core::{EventSource, ChannelSender, Channel}`：`id()`、`next_event()`、`acknowledge()`、`shutdown()`、`info()`、`connect()`；桌面渠道还可实现 `desktop_connector()`。运行时插件通过 `PluginChannel` 实现这些 trait，插件作者通常不直接实现 Rust trait，而是实现上述协议。未来接入层不得要求插件作者修改 `emo-core` 或 `emo-daemon`。

### 1.2 能力、状态与 fail-closed 点

渠道必须提供 `channel.receive_text`。只有声明 `channel.send_text` 且 `send_scope="conversation"` 时才能尝试发送；capability 只是元数据，**不代表授权**。发送仍由 daemon 的 `EMO_ALLOW_SEND` 和 channel/conversation allowlist 决定。`attachments` 在 v1 必须为 `false`，附件发送/下载 fail closed；email 的草稿、附件审批和动态凭据不能被伪装成 v1 channel。

发送授权的精确语义（B1）：

- `allow_send=false`：无论 allowlist 是否为空，`permits_channel` 对所有 channel 都返回 `false`，发送被全局否决。
- `allow_send=true` 且 `allowed_channels=[]`：**所有 channel 都允许**；非空时只允许精确匹配项。
- `allowed_conversations=[]`：**所有 conversation 都允许**；非空时只允许精确匹配项。`permits_conversation` 本身不检查 `allow_send`，因此必须与 channel gate 一起判断，不能只看它。
- 空 allowlist 的准确含义是：**它不能把发送打开**，但在 `allow_send=true` 后也**不会缩小**目标范围。把“空 allowlist”写成“空即拒绝/空即放行”都不准确。
- `EMO_ALLOW_SEND` 未设置时：候选 `6efdf6e5` 为 `false`，`master` 为 `true`。这是候选与主线最重要的行为差异之一。
- `EMO_ALLOW_SEND` 取值只接受 `1`/`true`/`TRUE`（开启）和 `0`/`false`/`FALSE`（关闭）；其它值（包括 `True`、`yes`、空串）使 daemon 启动失败，不按默认值猜测。

可检验的正反例：

| 场景 | `master` `340ea106` | 候选 `6efdf6e5` |
| --- | --- | --- |
| 全部默认，检查 channel `feishu` | `true` | `false` |
| 全部默认，检查 conversation `oc_any` | `true` | `true`（但 channel gate 仍拒绝发送） |
| `allow_send=true`，两个 allowlist 都为空 | `true` / `true` | `true` / `true` |
| `allow_send=true`，`allowed_channels=["feishu"]`，检查 `dingtalk` | `false` | `false` |
| `allow_send=true`，`allowed_channels=["feishu"]`，检查 `feishu` | `true` | `true` |
| `allow_send=false`，`allowed_channels=["feishu"]`，检查 `feishu` | `false` | `false` |
| `allow_send=true`，`allowed_conversations=["oc_a"]`，检查 `oc_b` | `false` | `false` |
| `allow_send=true`，`allowed_conversations=["oc_a"]`，检查 `oc_a` | `true` | `true` |
| `EMO_ALLOW_SEND` 未设置 | `true` | `false` |
| `EMO_ALLOW_SEND=0` / `false` / `FALSE` | `false` | `false` |
| `EMO_ALLOW_SEND=1` / `true` / `TRUE` | `true` | `true` |
| `EMO_ALLOW_SEND=True`、`yes`、空串 | 启动失败 | 启动失败 |

状态要求：

- 进程存在 **不等于** 平台已连接。v1 的 `null` 超时无法区分超时与断连，宿主保守保持 `connected=false`；v2 必须在空闲结果里显式上报当前连接状态，事件结果必须 `connected=true`。
- 有效入站消息、成功的 send ref 可以确认连接；错误、子进程退出、协议失败、shutdown 必须清连接状态。spawn、包校验成功和无关协议成功都不能置连接为 true。
- `connect_failed` 只代表非连接，不得标记已连接；`invalid_credential`、`invalid_config`、`missing_config` 是终态，插件宿主停止 child，修复前不可循环重试。
- `acknowledge()` 语义：带宿主侧去重的渠道只能在 daemon 确认接受后记录 id。插件不能在宿主确认前吞掉可能被平台重发的同一 id；宿主确认后的去重是权威。v2 渠道插件必须返回平台重发，由宿主在确认后去重。
- envelope 字段：`source`、`conversation_id`、`message_id`、`timestamp`、`sender_hash`、`kind`、`size`、`reply_to`、`mentions`，只含引用和元数据，不含正文、文本、content、payload、原始平台事件、凭据或附件 key。所有单个标识最多 512 UTF-8 字节；超限 envelope 拒绝，宿主停止 child 并重启 channel pump。去重只保留固定大小 SHA-256 digest，最多 2048 条，预算 131072 字节。

必须 fail closed 的点（候选 `6efdf6e5` 已实现；`master` 未提供插件宿主，不能套用为已实现）：

1. `manifest_version != 1`、`api_version != 1`、channel `protocol_version` 非 1/2、core 版本不在闭区间内。
2. `id` 非法、空/重复 capability、跨插件类型 capability、channel 缺 `channel.receive_text`、send capability 与 `send_scope` 不一致。
3. `entrypoint` 不是安全相对路径、含空段/`.`/`..`/绝对路径/shell 片段、根级保留名 `enabled` 或 `plugin.json`、父组件不是目录、组件含符号链接、目标不是普通文件、超过 256 MiB、SHA-256 不匹配。
4. `config_schema` 不是 `type: object, additionalProperties: false` 空 schema；未知 manifest 字段在 serde 层拒绝。
5. 声明为 `required: true` 的凭据未出现或为空；凭据值写入 manifest、包、命令行、日志或测试产物。`required: false` 的凭据缺失不会阻止启动。
6. 帧超限、协议版本不匹配、request id 不匹配、`ok`/`error_code` 矛盾、未知方法、附件操作。
7. daemon 未取得 home 独占锁就装载渠道；插件 mutate 与 daemon discovery/startup 交错导致半应用状态。

### 1.2.1 `credential_variables` 的精确形状（B2）

`permissions.credential_variables` 是**对象数组**，不是字符串数组；`environment_variables` 才是字符串数组。合法示例：

```json
"permissions": {
  "credential_variables": [
    { "name": "EMO_FEISHU_APP_ID", "required": true },
    { "name": "EMO_FEISHU_APP_SECRET", "required": true },
    { "name": "EMO_FEISHU_OPTIONAL_TOKEN", "required": false }
  ],
  "environment_variables": ["EMO_FEISHU_DOMAIN"]
}
```

精确规则：

- 每个凭据对象必须有且只有 `name` 与 `required`；`name` 是环境变量**名**，不是值；`required` 必须是 JSON boolean。
- `name` 遵循大写 ASCII 名称规则：首字符为 `A-Z` 或 `_`，后续为 `A-Z`、`0-9` 或 `_`；小写、空格、连字符、空串都拒绝。
- `required: true`：宿主在 spawn 前检查该变量存在且非空，否则 spawn 失败并返回脱敏诊断。
- `required: false`：缺失是合法的；存在时仍会转发给 child。
- `credential_variables[].name` 与 `environment_variables[]` 共享同一个唯一性集合；同一名称在任一列表重复都拒绝。
- 宿主先清空 child 环境，再只复制固定基础变量、manifest 声明的非秘密变量，以及存在且声明过的凭据；不会把凭据值写入 manifest、包、命令行或日志。

正例/反例（均可写成 fixture 断言）：

| 输入 | 结果 |
| --- | --- |
| `[{"name":"EMO_A","required":true}]`，环境有非空 `EMO_A` | 允许 spawn，变量被转发 |
| `[{"name":"EMO_A","required":true}]`，环境缺失或 `EMO_A=""` | spawn 失败 |
| `[{"name":"EMO_A","required":false}]`，环境缺失 | 允许 spawn，不转发 |
| `["EMO_A"]`（字符串而非对象） | manifest 反序列化失败 |
| `[{"name":"EMO_A"}]`（缺 `required`） | manifest 反序列化失败 |
| `[{"name":"EMO_A","required":"true"}]` | manifest 反序列化失败 |
| `[{"name":"emo_a","required":true}]` | manifest 校验失败 |
| `credential_variables` 与 `environment_variables` 同时声明 `EMO_A` | manifest 校验失败 |

`[尚未实现]` OS 级网络/文件沙箱：`network_domains` 只是审查元数据，不强制执行；原生 child 继承本机 OS 用户权限。不要宣称插件“被沙箱隔离”。

### 1.3 manifest 字段通用语义

v1 manifest 共 13 个顶层字段，渠道与 Harness 共用：

| 字段 | 必填 | 语义与约束 |
| --- | --- | --- |
| `manifest_version` | 是 | 必须为 `1`；包格式破坏性变化时递增。 |
| `id` | 是 | 插件标识，1–64 字节小写 ASCII 字母/数字/连字符，且以字母开头；安装目录名必须等于它。 |
| `display_name` | 是 | 非空、无控制字符、至多 64 字符；只作展示，不作标识符。 |
| `version` | 是 | 插件自身语义版本，与契约版本、core 版本独立。 |
| `plugin_type` | 是 | `channel` 或 `harness`。 |
| `api_version` | 是 | 宿主 API 语义版本，必须为 `1`。 |
| `protocol_version` | 是 | channel 为 `1` 或 `2`；harness 必须为 `1`。 |
| `core_compatibility` | 是 | `min_core_version` 与 `max_core_version` 闭区间；当前实现按三段语义版本比较。 |
| `entrypoint` | 是 | 包内相对可执行文件路径；见 1.2 的 fail-closed 规则。 |
| `integrity` | 是 | `sha256` 为 64 位小写十六进制；安装、list/info 与 spawn 前都会校验。 |
| `permissions` | 是 | 声明 `network_domains`、`credential_variables`（`{name, required}` 对象数组）、`environment_variables`（字符串数组）、`capabilities`、`send_scope`、`attachments`；只声明，不自我授权。 |
| `config_schema` | 是 | 当前仅接受空对象 schema；防止未校验用户配置跨边界。完整 schema 求值器尚未实现。 |
| `lifecycle` | 是 | `startup=on_demand`、`shutdown=graceful_then_terminate`、`crash_policy=bounded_restart`；`request_timeout_ms` 1–60000；`max_in_flight` 1–1024，但 v1 运行时实际串行化，有效并发为 1。 |

### 1.4 渠道一致性测试清单

新增渠道插件至少要通过下列测试类别；**未跑就不是“已接入”**。测试不得需要真实凭据或网络。

1. **包与 manifest**：13 字段齐全；未知字段拒绝；错误 `id`/`display_name`/版本范围/协议版本拒绝；未知或重复 capability 拒绝；channel 缺 `channel.receive_text` 拒绝；send capability 缺 `send_scope` 拒绝；`attachments=true` 拒绝；空 `config_schema` 校验。
2. **完整性**：篡改 entrypoint 字节、改 SHA-256、符号链接 entrypoint 或父目录、绝对路径、空路径段、保留根名、非普通文件、超大文件都必须拒绝。
3. **协议**：v1/v2 帧格式、2 MiB 边界、版本回显、request id 匹配、非法 UTF-8、`ok`/`error_code` 一致性、非 null `error_code` 覆盖 `ok=true`、期望方法白名单。
4. **状态与生命周期**：idle 上报连接状态；事件必须连接；`connect_failed` 非连接；credential/config 错误终态；child 退出/协议失败清连接；spawn 成功不清连接也不置连接；spawn/retry 有界；确认回调之前不记录去重 id。
5. **标识符**：512 字节边界与超限拒绝；每个字段（source/conversation/message/sender hash/reply/mentions）单独测；去重只保存固定 digest；确认前重发仍可投递，确认后重复被抑制。
6. **正文不落盘**：用唯一 canary 文本走一遍“入站 → 读取 → 发送 → 重启”，扫描数据库、日志、插件包、测试产物目录和临时目录中的文件字节，canary 不得出现；同时断言 store schema 只含 task facts 引用字段，不允许 `body/text/content/payload/plaintext/message_body` 之类列。envelope 的 Debug 输出不得打印正文。此口径对应现有 `canary_does_not_reach_disk_after_send_receive_and_restart` 与 store architecture test。
7. **不抢焦点**：只适用于桌面自动化渠道。用 fake desktop 记录所有 UI 操作，断言没有 activate/frontmost/点击非授权窗口/按键注入/修改剪贴板；锁定屏幕、辅助功能权限未知或撤销、目标不匹配时必须返回明确 `DesktopFailure` 且不能操作 UI。现有 `wechat_desktop_privacy` 测试覆盖部分语义，但当前仅为静态 fake，不是真实 GUI 证明；新增桌面渠道必须在自己的 fake/隔离环境里给出同等断言。
8. **显式发送授权**：按第 1.2 节的正反例表逐项断言，不能只测“默认拒绝”。至少覆盖：`allow_send=false` 时无论 allowlist 空/非空都拒绝 channel；候选默认拒绝而 `master` 默认允许（用于基线区分）；`allow_send=true` 且两个 allowlist 都为空时所有目标允许；非空 channel/conversation 列表的精确匹配与不匹配；`EMO_ALLOW_SEND` 的合法值、非法值启动失败，以及未设置时候选/主线的差异。桌面渠道还要人工目标批准与 draft/target 校验。现有 `policy_default_denies_send_until_explicitly_enabled` 和 `wechat_desktop_send_is_blocked_without_explicit_allowlist` 是参考，但前者只覆盖候选默认，不能单独证明 allowlist 语义。
9. **架构**：`emo-daemon` 与 `emo-cli` 生产依赖不静态链接 `emo-channel-*`；新增渠道只有插件包依赖。对应 `emo-plugin-host/tests/architecture.rs`。
10. **进程与隐私**：默认禁用；启用后按需启动；disable/remove 需 daemon 停止；凭据只按 manifest 名称传递且诊断脱敏；stderr 不进入日志；stdout 无内容。

## 2. Harness 契约

### 2.1 Harness 路径：候选与 `master` 的分界

存在两条 Harness 路径，不要混写：

- **内置文件型 registry（`master` 与候选都有）**：`crates/emo-harness/src/registry.rs` 的 `ADAPTERS` 列出 20 个官方 user-scope stdio 配置契约；`capability.rs` 保存路径解析/检测/项目层覆盖检查；`render.rs` 负责严格 JSON、TOML、YAML 的无损合并。`emo setup` 当前从这里生成计划。
- **Harness runtime plugin（仅候选 `6efdf6e5`）**：manifest 同为 13 字段；必须只声明 `harness.plan`，协议 v1；插件返回声明式 plan，CLI 保留路径授权、符号链接边界检查、0600/0644 mode 校验、base64 校验、锁写与回滚。冻结候选中 `plan_with_plugins()` 曾是 Codex 专用 overlay；本分支已把它泛化：按已启用 Harness plugin 的 manifest id 匹配 `ADAPTERS` 中的 native adapter，每个 adapter 独立快照、渲染、校验并替换自己的写入与报告条目；插件未检测到时保留内置计划。本分支只提供 Codex 可执行 runtime plugin；其它 Harness descriptor 在 `packaging/harness-adapters/` 仍是规划元数据，不是可执行 runtime plugin。

新增 Harness 插件必须实现 `harness.plan` 和 `shutdown`。plan 返回 `plugin_id`、`label`、`detected`、`evidence`、`writes`、`restart`；每个 write 含 `path`、`bytes_base64`、`mode`。插件不执行写操作，不启动 Harness，不读取凭据，不做登录。宿主是唯一的写入授权者。

### 2.2 plugin-v1 descriptor 13 字段逐个说明

以下字段与 1.3 同名同语义；Harness 特化如下：

| # | 字段 | 必填 | Harness 语义与特化 |
| --- | --- | --- | --- |
| 1 | `manifest_version` | 是 | 必须 `1`。当前 13 字段 descriptor 使用此版本。 |
| 2 | `id` | 是 | 小写 ASCII 标识符；现用示例：`amp`、`continue`、`cursor`、`devin-local`、`factory-droid`、`goose`、`gptme`、`junie-cli`、`opencode`、`pi`、`roo-code`、`t3-code`、`zed`。 |
| 3 | `display_name` | 是 | 展示名称，如 `Amp`、`Roo Code`；不得作为路径或命令依据。 |
| 4 | `version` | 是 | 插件版本；与 `adapter_version` 不是一回事。 |
| 5 | `plugin_type` | 是 | 必须 `harness`。 |
| 6 | `api_version` | 是 | 必须 `1`，与 host API 对齐。 |
| 7 | `protocol_version` | 是 | Harness **只能 1**；channel v2 不适用。 |
| 8 | `core_compatibility` | 是 | `min_core_version`/`max_core_version`，闭区间。当前一方渠道包（feishu/wecom）与 harness descriptor 均为 `0.1.0..=0.2.0`；codex 包为 `0.2.0..=0.2.0`，因为它安装的 Codex Skill 指向只有 0.2.0 才有的 `access-guide` 子命令。区间下界不得低于该包真正能工作的 core 版本。 |
| 9 | `entrypoint` | 是 | `bin/emo-plugin-<id>` 一类包内相对路径；descriptor 阶段允许尚未构建，但真正安装前必须存在、非符号链接、SHA-256 匹配。不能把“descriptor 存在”当成可执行。 |
| 10 | `integrity` | 是 | `sha256: "@SHA256@"` 模板由打包步骤替换为真实摘要；禁止通配、空值或关闭校验。 |
| 11 | `permissions` | 是 | Harness 当前必须 `capabilities: ["harness.plan"]`、`send_scope` 缺失、`attachments: false`。当前 13 个 packaging descriptor 还要求 `network_domains`、`credential_variables`、`environment_variables` 精确为空数组；通用 host 虽然允许声明合法项，但 descriptor 测试的精确期望尚未放宽。声明不是授权。 |
| 12 | `config_schema` | 是 | `{type:"object", additionalProperties:false, properties:{}}`；当前不允许未知配置字段。 |
| 13 | `lifecycle` | 是 | 固定 `on_demand` / `graceful_then_terminate` / `bounded_restart`，timeout 1–60000 ms，`max_in_flight` 1–1024（实际串行）。 |

现有 descriptor 与 `ADAPTERS` 的交叉检查（B3）不是“整个 Rust struct 序列化后全等”，而是 `packaging_descriptors_match_registry_metadata_and_closed_contract` 对指定字段做精确投影。新增 descriptor 必须满足下表；任何一项不等都失败。

| descriptor 字段 | 精确断言 |
| --- | --- |
| 顶层键集合 | 必须**恰好**是 13 个字段；多一个 `install_args`、少一个 `lifecycle` 都失败 |
| `manifest_version` | JSON 数字 `1` |
| `id` | 等于 descriptor 所在条目的 id，也等于 `ADAPTERS` 中该条目的 `id` |
| `display_name` | 等于 registry 的 `label`（不是 `id`，也不是 `version`） |
| `version` | 等于 registry 的 `adapter_version`（当前全为 `0.2.0`） |
| `plugin_type` | 字符串 `harness` |
| `api_version` | 等于 registry 的 `api_version`（当前全为 `1`） |
| `protocol_version` | 等于 registry 的 `protocol_version`（当前全为 `1`） |
| `core_compatibility` | 恰好为 `{"min_core_version": <adapter.core_min_version>, "max_core_version": <adapter.core_max_version>}`；不能多键或少键 |
| `entrypoint` | 恰好为 `bin/emo-plugin-{id}` |
| `integrity` | 测试只断言 `integrity.sha256 == "@SHA256@"`；不要求整个 `integrity` 对象全等（当前模板仅有 `sha256` 成员）。模板阶段不是实际摘要，打包后才替换 |
| `permissions` | 恰好为 `{"network_domains": [], "credential_variables": [], "environment_variables": [], "capabilities": ["harness.plan"], "attachments": false}`；不能出现 `send_scope` |
| `config_schema` | 恰好为 `{"type":"object","additionalProperties":false,"properties":{}}` |
| `lifecycle` | 恰好为 `{"startup":"on_demand","shutdown":"graceful_then_terminate","request_timeout_ms":5000,"max_in_flight":1,"crash_policy":"bounded_restart"}` |

注意：`lifecycle` 的 5000/1 是**这个 descriptor 测试的精确期望值**，不是 host 校验范围的全部；host 仍允许 1–60000 ms 和 1–1024，但当前 13 个 descriptor 必须写精确值。当前测试枚举 13 个 descriptor（`amp`、`continue`、`cursor`、`devin-local`、`factory-droid`、`goose`、`gptme`、`junie-cli`、`opencode`、`pi`、`roo-code`、`t3-code`、`zed`），`ADAPTERS` 另有 7 个 registry-only 条目没有 packaging descriptor；因此不能反推“20 个都有 descriptor”。每个 id 在 fixture 中还必须恰好出现一次。

可检验的正反例：

| descriptor 变化 | 预期 |
| --- | --- |
| `amp` 原样 | 通过 |
| 增加 `"install_args": ["bot","tools","add"]` | 顶层键集合失败 |
| `display_name` 从 `"Amp"` 改为 `"amp"` | 与 registry `label` 不等，失败 |
| `version` 从 `"0.2.0"` 改为 `"0.3.0"` | 与 `adapter_version` 不等，失败 |
| `entrypoint` 从 `"bin/emo-plugin-amp"` 改为 `"bin/emo-plugin-other"` | 失败 |
| `permissions` 增加 `"send_scope": "conversation"` | 精确对象断言失败 |
| `lifecycle.request_timeout_ms` 改为 `6000` | 精确对象断言失败（即使 host 范围允许） |
| `config_schema.properties` 增加一个配置键 | 精确 schema 断言失败（且 host 只接受空 properties） |
| fixture 中同一 id 出现两次 | “恰好一次”断言失败 |

### 2.3 `install_args` / `remove_args` 与 `<NAME>` 守卫

**现状**：PR #28 head 的 `packaging/harness-adapters/<tool>/plugin.json.in` 只有上述 13 字段，没有 `install_args`、`remove_args` 或 `<NAME>`。这些字段出现在尚未并入主线的连接器分支，仅支持 Orca `bot tools add/rm`，且 `emo setup` 与 `emo harness show` 尚未接入该 connector registry。也就是说，**不能把连接器命令执行当成已实现能力**。

契约 v1.1 目标（待核心改造后生效）如下：

- 连接器型 descriptor 使用参数向量，不含前置二进制；`<TARGET>` 替换为已解析的绝对路径，`<BOT>` 替换为 Harness 侧 bot handle，`<NAME>` 替换为已守卫的 tool name。其它占位符按未知字段/未知占位符拒绝，不原样透传。
- `install_args` 与 `remove_args` 中 `<NAME>` 必须**正好出现一次**，并且必须位于被校验的实际 name 槽位；只在无关参数里出现不算。Orca 的 add 槽位是 `--name <NAME>`，remove 槽位是命令后的 name 参数。
- 模板必须精确匹配已审查的 CLI grammar。Orca grammar 为 `bot tools add <TARGET> --name <NAME> --bot <BOT>` 与 `bot tools rm <NAME> --bot <BOT>`；任何二进制名或参数序列不匹配都拒绝。禁止 shell 字符串、拼命令、隐式 overwrite。
- `tool_name` 必须非空、不以 `-` 开头、不含空白或控制字符。它同时用于冲突检查和实际命令，保证“检查的名字”和“操作的名字”是同一个。
- add 前必须读取 Harness 自己的列出结果：同名工具（包括 bot 自有和 inherited）一律拒绝安装，不先 rm、不覆盖。remove 只允许移除 bot 自有且确认已注册的工具；继承工具不可移除。
- 需要人工登录/授权的步骤只能作为提示文本，库/planner 不代替人类执行。
- 违反以上任一条即 `ToolNameNotGuarded` 或相应 fail-closed 错误，不能退化为硬编码 name。

### 2.4 渲染规则：合法配置与必须拒绝

候选 `6efdf6e5` 中已实现的 fail-closed 规则应提炼为新增 Harness 的一致性要求；`master` 没有 runtime plugin 路径，不能把这些规则说成主线已具备。插件/适配器引用时必须逐条满足：

1. **路径**：`emo-mcp` 命令与 `EMO_HOME` 必须是绝对路径且 UTF-8可编码；配置路径默认相对 user home，不能猜 workspace 路径；location override 必须以官方路径为准，未知 override 不猜路径。
2. **JSON**：只接受严格 JSON；JSONC 不支持。JSONC/strict JSON 同时存在导致读取歧义时 fail closed，不猜客户端读哪个。重复对象键在任意深度拒绝，避免 last-wins 丢掉安全策略。非 object 根、容器不是 object（`mcpServers`、`amp.mcpServers`、`mcp.servers`、`context_servers`）拒绝。
3. **YAML**：只接受单文档 mapping；重复 mapping key 拒绝。Continue 必须已有 `name`、`version` 非空字符串和 `schema: v1`；Goose 必须已有共享配置。Goose 的 alias、`<<` merge key、tag 全部拒绝。
4. **TOML**：只接受可解析 TOML；目标容器必须是 table/array-of-tables；`gptme` 的 `mcp.enabled`/`auto_start=false` 不得被静默改成 true；配置必须保持注释无损。`CodexToml` 在 `mcp_servers.emo` 写入绝对 command 和 `EMO_HOME`。
5. **遮蔽与层**：`gptme` 的同级 `config.runtime.toml` / `config.local.toml` 存在即中止；workspace 与 `.github` 下的 `gptme.toml`、`gptme.local.toml`，Pi 的 `.pi/mcp.json`，T3 的 `projectSettingsOverrides[*].mcpServers.emo`，凡可能遮蔽或禁用 user-scope server，都必须在明确确认前拒绝。项目配置只在给定 workspace root 检查，不向上遍历父目录，不执行任何 Harness 二进制。apply 前重读并逐字节确认计划期间的项目配置快照未变。
6. **符号链接**：workspace 项目配置路径的任一段含符号链接，或路径逃出 workspace scope，拒绝读取；非普通文件拒绝。插件写计划在授权 root 及其以下不得跟随符号链接，授权 root 本身也不能是链接；目标若是链接，保留链接而不是原子替换成普通文件。
7. **既有 emo 条目**：非 Claude JSON 适配器若已有 `emo` 条目且与计划完全一致才允许保留；不一致/重复则要求人工 review。不得重置第三方 disabled/tool filter/approval 策略；不得自动批准工具调用。
8. **写权限与 mode**：CLI 接受插件写之前验证精确路径、精确 mode（config `0600`、skill `0644`）、base64 合法；写操作用锁、临时文件、原子 rename、失败回滚，零化字节缓冲。终端展示文本先做 terminal-safe 过滤。
9. **内容与秘密**：Harness 配置中只写本地 stdio server 引用与 `EMO_HOME`，不写凭据、消息内容或附件。诊断保持 content-free；TOML 诊断不得引用用户原始行。

### 2.5 Harness 一致性测试清单

1. **descriptor**：13 个顶层键精确匹配；`display_name==label`、`version==adapter_version`、`entrypoint=="bin/emo-plugin-{id}"`、`integrity.sha256=="@SHA256@"`、`permissions`/`config_schema`/`lifecycle` 精确对象匹配（见 2.2 表）；`harness.plan` 唯一 capability；`attachments=false`；没有 send scope；每个 fixture id 恰好一次。不要只比较 `id`/`api_version`/`protocol_version` 就宣称通过。
2. **integrity**：模板 SHA 占位符被替换；缺失/篡改可执行 fail closed；未知占位符拒绝。
3. **plan 协议**：v1 版本回显、request id 匹配、2 MiB 边界、错误码一致；未知方法拒绝；detected=false 时无 writes。
4. **路径授权**：任何不在 registry/宿主席白名单内的路径拒绝；override 只在官方允许时使用；相对路径、非 UTF-8、越界路径拒绝。
5. **格式**：严格 JSON 含注释/尾逗号/重复 key 拒绝；JSONC 歧义拒绝；YAML 重复 key、alias、tag、merge key 拒绝；TOML 非法或 disablement 被覆盖拒绝；非目标容器类型拒绝。
6. **遮蔽与层**：项目层 override 检测为只读；快照变化 fail closed；gptme runtime/local 层存在即拒绝；不修改 project config。
7. **符号链接**：workspace 组件链接、授权 root 链接、目标链接、父目录链接分别测；均不得跟随或替换链接。
8. **写入**：固定 mode、base64 错误、重复/缺失必需 write、超出授权路径、`detected=false` 仍有 writes，全部拒绝；原子写入失败可回滚；执行后权限与文件内容正确。
9. **`[尚未实现]` 连接器约束**：若引入 connector descriptor，测试模板精确 grammar、`<NAME>` 正好一次且位于实际 name 槽位、硬编码 name 拒绝、同名/inherited 工具拒绝安装、非自有工具拒绝移除、需要人工认证时只给提示不执行命令。
10. **隐私**：插件不写凭据/消息内容，不把配置字节写入日志或测试产物；evidence/restart 文本经 terminal-safe 处理。

## 3. 注册点目录：今天新增一个渠道/适配器必须手改哪些核心文件

下表是冻结候选 PR #28 head `6efdf6e5` 的实际耦合证据；它不表示 `master` 已有插件宿主。`master` `340ea106` 没有 `emo-plugin-host`，因此“只写插件”在主线尚未成立，本表是其候选路径上仍需消灭的耦合。**契约 v1 的目标是让这张表变空或只保留声明式一行**；今天它还远非空表。所有路径相对仓库根。

| # | 必须手改的核心位置 | 新增渠道 | 新增文件型 Harness | 新增 connector Harness | 今天为什么必须改 | v1 目标如何消灭 |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `Cargo.toml` workspace `members` / `[workspace.dependencies]` | ✓ | — | — | channel crate（含 host-native 与 plugin-backed）必须编译进 workspace | 插件独立构建，不放 workspace member |
| 2 | `crates/emo-onboarding/src/lib.rs` 的 `ChannelDescriptor`、`CHANNELS`、`ConfigField`、`FieldValidation`、`validate_field()`、`diagnose_channel()` | ✓ | — | — | doctor/channel ids/credential guide 依赖静态表；新字段校验类型要加 enum 变体与 match 分支 | `[尚未实现]` 从插件 manifest 声明式生成 descriptor；校验用受控规则集/插件自述，不写平台分支 |
| 3 | `crates/emo-plugin-host/src/lib.rs` 的 `PLUGIN_BACKED_CHANNEL_ADAPTERS` | ✓ | — | — | plugin-backed adapter 警示表硬编码 id/display/env 名 | `[尚未实现]` 由内置/历史适配器声明文件生成，新增插件不进该表 |
| 4 | `crates/emo-daemon/src/host_channels.rs` 与 `crates/emo-daemon/src/main.rs` 的装载入口 | ✓ | — | — | 工厂合并 host-native 适配器表与 `PluginManager::enabled_channels()`；host-native 表仍硬编码通道 crate、id、env 名 | 保持通用 factory；每迁移一个 wrapper 就从 host-native 表移入 plugin-backed 表 |
| 5 | `plugins/default-profile.json` | ✓ | ✓（参考） | ✓（参考） | 默认 profile 是审核过的显式列表；新增插件若要推荐安装必须登记 | `[尚未实现]` profile 可声明式引用插件包，但上线前仍应人工审核；这行最多保留声明式一条 |
| 6 | `packaging/plugins/<id>/plugin.json.in` 与 `scripts/package-plugins.sh` 的 `package()` 清单 | ✓ | ✓ | ✓ | 打包脚本显式列出三个可构建 plugin 包 | `[尚未实现]` 根据包目录约定自动发现，或 CI 声明式清单；不要改脚本内产品分支 |
| 7 | `crates/emo-harness/src/registry.rs` 的 `ADAPTERS` | — | ✓ | ✓（另一 registry） | 20 个官方配置契约硬编码；`emo setup` 只认这里的 id | `[尚未实现]` 改为从插件 descriptor 装载 |
| 8 | `crates/emo-harness/src/capability.rs` 的 `Format` enum 及 `default_file/config_path/skill_path/has_ambiguous_jsonc/has_unsafe_config_layers/project_override_paths/has_project_emo_override_in/detect` | — | ✓ | — | 新格式和新官方路径必须写 Rust match 分支；本项目层遮蔽规则因工具而异 | `[尚未实现]` 描述性规则进插件 manifest/规则数据，核心只解释通用规则 |
| 9 | `crates/emo-harness/src/render.rs` 的 `render()` 与各 `render_*` 函数 | — | ✓ | — | JSON/TOML/YAML 渲染根据该 `Format` 分支；新格式必须改核心序列化器 | `[尚未实现]` 插件返回经过授权的写计划，核心只做通用安全校验 |
| 10 | `crates/emo-harness/src/lib.rs` 的 `pub use` 导出 | — | ✓ | ✓ | 新模块/类型需导出给 CLI | 插件化后核心不应为新平台改导出 |
| 11 | `crates/emo-cli/src/main.rs` 的 `HarnessAction::Show` 格式 match | — | ✓ | ✓ | `harness show` 对 10 种格式硬编码人类说明 | `[尚未实现]` 说明文本由适配器/插件提供且经 terminal-safe 过滤 |
| 12 | `crates/emo-cli/src/setup.rs` 的 `SetupOptions::from_env`、`plan()`、`plan_with_plugins()` | — | ✓ | ✓ | native 路径 redirect、project override 校验、通用 Harness overlay 都在核心 | `[尚未实现]` 通用 plan 管线 + 插件声明；本分支的 overlay 已按 adapter id 泛化，不再有 `plugin_id=="codex"` 和固定两路径硬编码 |
| 13 | `crates/emo-harness/tests/fixtures/install.json` 与 `tests/install_contract.rs` | — | ✓ | — | `install.json` fixture 实际包含全部 20 个 `ADAPTERS` 条目，`every_registered_adapter_has_a_local_install_contract` 断言 fixture ids 与 `ADAPTERS` ids 集合相等；13 只是 descriptor 测试枚举的 packaging descriptor 数，不是 fixture 条目数。新增 adapter/descriptor 要同步 fixture 或 descriptor 测试 | 可保留通用一致性测试，但不应枚举每个插件路径 |
| 14 | `crates/emo-core/tests/docs_index.rs` 及 `docs/subsystems/*` 索引 | ✓ | ✓ | ✓ | 文档索引测试覆盖本地链接；新子系统文档必须挂进索引 | 插件目录自带文档链接，核心索引仅保留通用入口 |
| 15 | `packaging/harness-adapters/README.md`、`docs/install.md`、`docs/security.md`、`docs/harness-matrix.md` | — | ✓ | ✓ | 支持矩阵/限制需人工维护 | 部分可声明式生成；本文不改这些正在集成的文档 |

注：`crates/emo-channel-<id>/src/*` 与 `crates/emo-plugin-<id>/src/main.rs` 是新增渠道自己的实现目录，不算“核心修改”；如果新人必须同时改上表任一行，就不满足“只写插件”。

## 4. 版本与冻结规则

### 4.1 版本号怎么升

- `manifest_version`：包布局或字段语义破坏性变化时递增。v1 当前拒绝未知字段；增字段必须走兼容评审，不能静默放宽。
- `api_version`：host 对 manifest 的解释、权限/生命周期语义破坏性变化时递增。
- `protocol_version`：wire 格式破坏性变化时递增。channel v2 改变 idle result 以携带显式 connectivity，host 保留 v1 兼容；Harness 仍为 v1。
- 插件 `version`：插件自身 semver，独立升级，不改变契约。
- `core_compatibility`：闭区间；插件作者不能通过扩大上限声称未验证兼容。
- 契约文档版本：本文描述 v1；`install_args`/`remove_args`/`<NAME>` 连接器条款标为 v1.1 目标，只有核心改造完成、通过一致性测试并进入主线后，才能从 `[尚未实现]` 转为“主线已实现”。候选分支上的实现最多标为“候选已实现”。

### 4.2 什么算破坏性变更

以下任一都是破坏性变更，必须升版本而不是 v1 补丁：

- 删除或重命名 manifest 顶层字段；改变字段类型或必填性；改变 capability 字符串含义。
- 改变 JSON 行帧格式、方法名、参数/结果形状、`ok`/`error_code` 语义。
- 改变 envelope 字段、identifier 上限、去重承诺、连接状态语义。
- 把原来 fail closed 的情况改为默认允许，或把默认拒绝变成隐式放行。
- 让插件获得新的宿主中介能力（执行 shell、任意路径写、附件、审批、网络代理）而不经新版本评审。
- 把 native child 的 OS 权限包装成“沙箱保证”。

### 4.3 契约回归：核心为新平台加分支

新增渠道/Harness 时，在 `emo-core`、`emo-daemon`、`emo-plugin-host`、`emo-harness`、`emo-cli` 中写 `if platform == ...`、`match Format::<new>`、新 `FieldValidation` 变体、专用 `plugin_id=="codex"` overlay 或专用两路径校验，均算 **契约回归**（本分支的 overlay 已按 adapter id 泛化）。例外只能是：

1. 修复已有安全边界的通用加固；
2. 契约版本升级时新增通用规则类型；
3. host-native 渠道（email 以及尚无 runtime wrapper 的 base 渠道）这类明确记录、集中在 `HOST_NATIVE_ADAPTERS` 表的迁移期例外；它们不得扩散进 v1 channel 插件。

## 5. 一页接入指南

### 5.1 新增渠道

1. 在插件自己的包目录建 `plugin.json` 和 `bin/<executable>`；`id` 用小写 ASCII，目录名与 `id` 一致。
2. 填 13 个 manifest 字段；channel 协议建议 v2；声明 `channel.receive_text`，需要发送才声明 `channel.send_text` 与 `send_scope:"conversation"`；`attachments` 保持 false。
3. 实现 `channel.next_event`、`channel.send_text`、`shutdown`；envelope 只带引用；显式上报 connectivity；按 `error_code` 生命周期返回错误；在宿主确认后再记录去重 id。
4. 只通过 `credential_variables: [{name, required}]` 声明凭据名和必填性；`environment_variables` 用字符串数组；环境变量名不含真实值；stdin/stdout 严格 JSON 行；不向 stdout/stderr 写正文。
5. 计算 entrypoint SHA-256，填入 `integrity.sha256`；按打包约定生成安装包。
6. 用 fake/本地 fixture 跑第 1.4 节全部一致性测试，尤其是 canary 不落盘、不抢焦点（桌面渠道）、显式发送授权。
7. 安装并默认禁用；由操作员审查 manifest、设置凭据、`emo plugin enable <id>`；发送由 `EMO_ALLOW_SEND=1` 和 allowlist 单独授权。
8. `[尚未实现]` 若要让 `emo doctor`/channel ids 认识新渠道，今天还必须改 onboarding 静态表；这是契约缺口，不应由插件作者承担，接入验收时应记录为“需核心改造”。

### 5.2 新增 Harness

1. 先判断类型：文件型 user-scope stdio 配置，还是通过 Harness 自带 CLI 注册 connector。前者当前有内置 registry；后者仅有未启用的 connector 分支。
2. 插件包按 13 字段 descriptor 填写；`plugin_type:"harness"`、`protocol_version:1`、唯一 capability `harness.plan`、空 config schema、`attachments:false`。
3. 实现 `harness.plan`：返回 `plugin_id`、`label`、`detected`、`evidence`、`writes`、`restart`；writes 只给绝对路径、base64 字节和精确 mode；不自己写文件、不启动客户端、不登录。
4. 在宿主侧运行第 2.5 节一致性测试：descriptor 与 registry fixture、路径授权、JSONC/重复键/遮蔽/符号链接/mode/回滚。
5. 若引入 connector：先完成 v1.1 核心改造，再允许 `install_args`/`remove_args`；严格按 `<NAME>` 守卫规则验收，硬编码名字一律拒绝。
6. 安装后保持 disabled，由 `emo plugin enable` 显式启用；`emo setup` 只执行经过授权的 plan。
7. `[尚未实现]` 今天新增文件型 Harness 仍需改 `emo-harness` 的 registry/Format/render 和 CLI show；新增 connector 仍需改 connector registry 与 CLI 接线。这不是“只写插件”，接入验收时必须明示。

### 5.3 完成定义（Definition of Done）

一个接入只有同时满足以下条件才算通过契约 v1：

- 插件作者没有修改第 3 节表中的任何核心文件；
- 包/协议/能力/隐私/状态/渲染相关的一致性测试全部通过；
- 默认禁用、显式启用、显式发送授权、不持久化正文、不抢焦点（桌面渠道）均被测试证明；
- 没有声称附件、邮件草稿/审批、OS 沙箱或 connector 命令执行等未实现能力；
- 若因 `[尚未实现]` 条款需要改核心，验收结论必须写成“契约尚未达标，需要先做核心改造”，不能写成“已接入”。
