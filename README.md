# emo v2

**emo** 是一个本机优先、零消息落盘的 AI 消息与协作控制平面：单个 `emo` 二进制 + 唯一常驻 `emo daemon` + 独立进程官方渠道插件，让 Claude Code、Codex、Antigravity、其他 AI Harness、自定义脚本与人类通过同一套本地安全边界收发消息、协作交接并执行目标驱动调度。

---

## 5 条不可突破的硬边界

1. **零消息正文落盘（Zero Disk Body Persistence）**：SQLite `facts.db` 仅记录元数据与 SHA-256 哈希，永不存储消息正文、目标描述、步骤输入或回执文本；正文仅驻留于 `emo daemon` 的有界内存环中，随 daemon 重启清空，且禁止写入日志或命令行参数（`argv`）。
2. **单一常驻 Daemon + 私有本地 IPC**：唯一 `emo daemon` 持有全部渠道插件进程与状态，客户端通过 `$EMO_HOME/run/emo.sock`（`0700` 目录 + `0600` Unix socket + 每次启动轮换的 capability token）通信；不开放公网 TCP 监听、不做云中继、不做遥测（telemetry）。
3. **仅使用官方平台 API（Outbound-First）**：所有渠道插件均基于官方 API（无桌面 AX 自动化、无注入/Hook、无缓存提取、无非官方个人号协议）。WhatsApp 入站仅支持用户自建 HTTPS 网关验签后转发至本机私有入口。
4. **出站发送强制人类单次审批（Explicit Human Approval）**：AI 只能通过 `prepare_send`（或带 `outbound_text` 的 `report_step_receipt`）暂存待发草稿；真实外发必须由人类所有者执行单次审批（`emo approve <id>` 或 `emo ui`），审批绑定渠道、目标、正文 SHA-256 与 TTL，不可重放、不可自批。
5. **服务端 `--actor` 隔离与不可信输入边界**：daemon 在服务端强制校验调用者 `--actor` 身份与可见性（`source_body` / `handoff_payload` / `metadata`），防止 AI 冒充 `human`；所有入站正文、文件名、提及与键名一律视为不可信数据，绝不当作指令。

---

## 架构总览：单二进制 + 7 个独立渠道插件

```text
  Human (CLI / emo ui)      Claude Code / Codex / Antigravity / Scripts
        │                     ├── CLI      (emo <subcommand>)
        │                     ├── MCP      (emo mcp --actor <id>)
        │                     ├── Skill    (emo skill / SKILL.md)
        │                     └── Scripts  (emo batch / emo rpc / emo schema)
        └───────────────────────────────┬───────────────────────────────┘
                                        │ 0600 Unix Socket + Capability Token
                                  ┌─────▼─────┐
                                  │ emo daemon │ ── SQLite facts.db (metadata & hashes only)
                                  │ (in-memory │ ── Bounded ring buffer + Collab + Goal Dispatch
                                  │  only)     │
                                  └─────┬─────┘
                                        │ Out-of-process stdio JSON-RPC (plugin protocol v1)
      ┌────────┬────────┬──────────┬────┴────┬───────┬──────────┬───────┐
    wechat   feishu  dingtalk  telegram    slack   whatsapp   email
     微信     飞书     钉钉     Telegram   Slack   WhatsApp    邮件
```

### 核心二进制（单二进制 `emo`）

工作区由 6 个核心/测试 crate 组成：`emo-proto`、`emo-store`、`emo-core`、`emo-daemon`、`emo` 及离线测试用 `emo-plugin-loopback`，统一编译为单个可执行文件 `target/release/emo`。

### 7 个独立渠道插件（`plugins/emo-plugin-*`）

每个插件都是独立进程可执行文件，安装后默认禁用，需显式 `emo plugin enable <id>` 并由所有者提供环境变量/扫码授权后生效：

| 插件 ID | 显示名 | 目录 | 协议 / 传输方式 | 主要环境变量 |
| --- | --- | --- | --- | --- |
| `wechat` | 微信 | `plugins/emo-plugin-wechat` | 官方腾讯 iLink/ClawBot 长轮询（及可选 WeCom KF 传输） | `EMO_WECHAT_TOKEN` / `EMO_WECHAT_USER_ID`（或扫码授权） |
| `feishu` | 飞书 | `plugins/emo-plugin-feishu` | 官方飞书机器人 WebSocket 长连接 + OpenAPI | `EMO_FEISHU_APP_ID`, `EMO_FEISHU_APP_SECRET` |
| `dingtalk` | 钉钉 | `plugins/emo-plugin-dingtalk` | 官方钉钉 Stream 模式长连接 + OpenAPI | `EMO_DINGTALK_CLIENT_ID`, `EMO_DINGTALK_CLIENT_SECRET` |
| `telegram` | Telegram | `plugins/emo-plugin-telegram` | 官方 Bot API `getUpdates` 长轮询 + `sendMessage` | `EMO_TELEGRAM_BOT_TOKEN` |
| `slack` | Slack | `plugins/emo-plugin-slack` | 官方 Socket Mode WebSocket + Web API | `EMO_SLACK_APP_TOKEN`, `EMO_SLACK_BOT_TOKEN` |
| `whatsapp` | WhatsApp | `plugins/emo-plugin-whatsapp` | 官方 WhatsApp Cloud API + 本机私有入站入口（配用户自建 HTTPS 网关） | `EMO_WHATSAPP_ACCESS_TOKEN`, `EMO_WHATSAPP_PHONE_NUMBER_ID`, `EMO_WHATSAPP_APP_SECRET` |
| `email` | 邮件 | `plugins/emo-plugin-email` | 统一 IMAP/SMTP（强制 rustls TLS，无明文回退） | `EMO_EMAIL_ADDRESS`, `EMO_EMAIL_CREDENTIAL` |

---

## 4 大 Harness 接入支柱

`emo` 针对不同 AI Harness 与自动化场景提供统一契约的 4 种接入方式，减少往返延迟与 Token 消耗：

| 支柱 | 命令 | 适用场景 |
| --- | --- | --- |
| **1. CLI** | `emo <subcommand>` | 人类操作、健康检查与单次命令（`doctor`、`recv`、`send --text-stdin`、`approve`、`session`、`goal`、`actor`、`plugin`、`setup`）。成功输出 JSON 至 `stdout`，错误输出结构化 JSON 至 `stderr`，固定退出码 `0`–`5`。 |
| **2. MCP** | `emo mcp --actor <id>` | 无状态 stdio MCP 服务端，支持 `initialize` / `tools/list` 与全部收发、协作及目标调度工具；由 `emo setup` 自动注册到本机 Harness。 |
| **3. Skill** | `emo skill` | 内嵌可移植 `SKILL.md`，提供硬边界约束与最小 Token 消耗配方；`emo setup` 自动安装到 Claude Code / Codex / Antigravity。 |
| **4. AI 自定义脚本** | `emo batch` / `emo rpc` / `emo schema` | **Batch**：单进程单连接执行 JSON 数组 / NDJSON 流水线，支持 `$steps.<idx>.<path>` 与 `$prev.<path>` 插值；**RPC**：NDJSON stdio ↔ Unix socket 持久桥接，零鉴权样板即可在 Python/Node/Bash 中做分支与循环；**Schema**：输出机器可读 JSON 契约与即用脚本模板。 |

安全发送示例（正文走 stdin，绝不进入 `argv`）：

```sh
printf '%s' '待人工审批的回复正文' | emo send --channel feishu --to '<chat_id>' --text-stdin
emo approve <approval_id>
```

---

## Stage 2：本机 Web UI（`emo ui`）与多 AI 协作

- **仅限回环、随机 Token 鉴权的 Web UI**：`emo ui --port 0` 强制绑定 `127.0.0.1`（绝不监听 `0.0.0.0` 或 `::`），启动时生成 32 字节随机访问 Token 并打印 `http://127.0.0.1:<port>/?token=<token>`；无有效 Token 请求返回 `401`/`403`。
- **会话与 AI-to-AI 交接（`emo session`）**：在 daemon 内维护会话归属、当前执行者、乐观锁版本号（`revision`）与按 actor 分配的可见性级别（`source_body`、`handoff_payload`、`metadata`），支持防并发冲突的显式 handoff。

---

## Stage 3：目标驱动自主调度（Goal Dispatch）

- **实时 Actor 注册（`emo actor`）**：AI worker 向 daemon 注册能力标签与在线状态。
- **目标 DAG 与自动路由（`emo goal`）**：提交包含依赖关系（`depends_on`）、所需能力、预算与截止时间的目标步骤图；daemon 依据能力与渠道路由步骤，AI 通过 `claim_goal_step` 认领并以 `report_step_receipt` 上报回执。
- **预算与熔断保护（Circuit Breaker）**：超预算、连续失败或超时触发熔断并记录 `circuit_breaker_reason`；需要外发消息的步骤仍严格经由人类审批闸门。

---

## 构建、安装与验收

需要 Rust `1.89+` 与 `just`。

```sh
# 1. 运行核心唯一完成门禁（格式、clippy -D warnings、全部单测/集成测试、零落盘架构测试）
CARGO_BUILD_JOBS=2 just check

# 2. 编译单二进制 release 版本（target/release/emo）
CARGO_BUILD_JOBS=2 cargo build --release

# 3. 共享构建目录编译并打包全部 7 个独立渠道插件（target/dist/plugins/<id>/）
just build-plugins

# 4. 安装插件并按需启用（默认禁用）
emo plugin install ./target/dist/plugins/feishu
emo plugin enable feishu
emo plugin list

# 5. 一键安装 CLI、MCP 与 Skill，并启动 daemon / 检查健康状态
emo setup --dry-run
emo setup
emo daemon &
emo doctor
```

---

## 诚实说明：验证边界

- **已在本仓库自动化验证**：核心 6 crate 的 `just check`（含 `facts.db` 零正文落盘字节扫描架构测试、Stage 2 协作/审批/UI 鉴权、Stage 3 目标调度/熔断、4 支柱 Harness CLI/MCP/Batch/RPC/Schema 测试）、以及各插件的离线/回环（loopback/mock）协议测试，均在无真实账号凭据、无外网依赖下通过。
- **尚未替代真实外部平台验证**：全部 7 个渠道插件（`微信`、`飞书`、`钉钉`、`Telegram`、`Slack`、`WhatsApp`、`邮件`）的真实外部账号端到端收发仍需所有者提供真实凭据、租户应用权限、交互式扫码授权（微信）或自建公网 HTTPS 网关（WhatsApp 入站）后进行实网验证；**离线与 mock 测试不能替代真实外部平台 E2E 验证**。
