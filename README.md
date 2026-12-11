# emo

[![Release](https://img.shields.io/badge/Release-v0.3.0-10B981)](docs/releases/v0.3.0.md)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust)](Cargo.toml)
[![License](https://img.shields.io/badge/License-Apache--2.0-blue)](Cargo.toml)
[![Core Binary](https://img.shields.io/badge/Core%20Binary-2.90%20MiB%20(1.62%20MiB%20gz)-brightgreen)](#实测性能基准)
[![macOS App](https://img.shields.io/badge/macOS%20emo.app-4.05%20MiB%20(2.20%20MiB%20gz)-teal)](#实测性能基准)
[![Zero Disk Body](https://img.shields.io/badge/Disk%20Message%20Body-0%20Bytes-success)](#五条永不妥协的硬边界)
[![7 Platforms](https://img.shields.io/badge/Native%20Clients-4%20Desktop%20%2B%203%20Mobile-blueviolet)](#7-端独立原生客户端矩阵)

**万物皆会话 · 面向人与 AI 的统一实时会话总线（Universal Real-Time Conversation Bus）**

> 类比：`ego-browser` 是让 AI 和人极速、隔离操作网页的统一浏览器底座；**`emo`** 是让 AI 和人极速、隔离互通一切人与 AI 对话的统一会话底座，无缝支撑 **人 ↔ 人、人 ↔ AI、AI ↔ AI** 实时协作。

剥掉外壳后，微信聊天、邮件往来、Codex / Claude Code / Gemini 里的 AI 对话本质全是「实时会话（Conversation）」。`emo` 用**单个纯 Rust 核心二进制 + 唯一常驻本地守护进程 + 100% 渠道无关的双层插件协议**，贯通极致产品指标：**体积最小、启动最快、渲染最快、响应最快、延迟最低、内存最低、AI 调度 Token 消耗最低**。

---

## 核心架构：三层解耦模型

```text
┌──────────────────────────────────────────────────────────────────────────────────┐
│                          上游：标准渠道插件（平等接入）                          │
│                                                                                  │
│  [ 7 大传统个人号社交软件与邮件 ]          [ AI Harness 工具会话（第二阶段） ]   │
│  微信 · WhatsApp · Telegram · 飞书         Codex · Claude Code · Gemini          │
│  钉钉 · Slack · 统一邮件                   Antigravity · 其他兼容 Harness        │
└────────────────────────────────────────┬─────────────────────────────────────────┘
                                         │ 独立进程 stdio JSON-RPC（双层插件协议）
                                         ▼
┌──────────────────────────────────────────────────────────────────────────────────┐
│               中枢：emo 统一实时会话总线（纯 Rust · 100% 渠道无关）              │
│                                                                                  │
│  • 唯一常驻 emo-daemon  │ 有界内存消息环（正文 0 B 落盘） │ SQLite facts.db      │
│  • 双层插件协议         │ 4 项公共能力 + 插件自声明自实现独特扩展能力            │
│  • 统一平台花名册       │ 接管必显式纳入视图（杜绝后台黑箱）                     │
│  • 两级层叠接管配置     │ 全局默认 + 单会话/联系人/群覆盖（Harness/模型/策略）   │
│  • 防死循环与审批闸门   │ 默认人类单次审批外发 + 授权自动回复 AI↔AI 熔断         │
│  • 一键溯源定位协议     │ LocateInSourceApp（拉起原 App + 闪烁高亮框确认）       │
└────────────────────────────────────────┬─────────────────────────────────────────┘
                                         │ 0600 Unix Socket + 启动轮换 Capability
                    ┌────────────────────┴────────────────────┐
                    ▼                                         ▼
┌────────────────────────────────────┐  ┌──────────────────────────────────────────┐
│       下游 A：任意 AI Harness      │  │       下游 B：人类 7 端原生客户端        │
│          （标准接入四件套）        │  │       （4 桌面 + 3 手机，零 Electron）   │
│                                    │  │                                          │
│  1. CLI     emo <subcommand>       │  │  桌面：macOS / Windows / Linux           │
│  2. MCP     emo mcp --actor <id>   │  │         HarmonyOS PC (2in1)              │
│  3. Skill   emo skill (SKILL.md)   │  │  手机：iOS / Android                     │
│  4. Script  emo batch / emo rpc    │  │         HarmonyOS 手机 (E2EE 直连)       │
└────────────────────────────────────┘  └──────────────────────────────────────────┘
```

### AI 接入四件套（面向极低延迟与极低 Token 消耗）

| 支柱 | 入口 | 适用场景 |
| :--- | :--- | :--- |
| **1. CLI** | `emo <subcommand>` | 人类操控、运维排查与原子命令（`doctor`、`conversations`、`contacts`、`history`、`recv`、`send --text-stdin`、`approve`、`roster`、`session`、`goal`、`plugin`、`action`）。 |
| **2. MCP** | `emo mcp --actor <id>` | 无状态 stdio MCP 服务端（17 项工具），由 `emo setup` 自动注册到 Claude Code / Codex / Antigravity，服务端强制隔离 `--actor`。 |
| **3. 可移植 Skill** | `emo skill` | 内嵌精简 `SKILL.md`，固化硬边界与最小 Token 消耗配方，跨 Harness 零改造复用。 |
| **4. AI 自定义脚本** | `emo batch` / `emo rpc` / `emo schema` | `emo batch` 单进程单连接流水线（支持 `$steps.<idx>.*` / `$prev.*` 插值）；`emo rpc` 持久 NDJSON 桥接供 Python / Shell / Node 编排分支循环；`emo schema` 输出完整机器可读契约。 |

---

## 实测性能基准

以下数据均来自 **`v0.3.0`** 在 **macOS ARM64 (`aarch64-apple-darwin`)** 上运行 `emo rsi bench` 及 `scripts/package-release.sh 0.3.0 --build` 的真实测量结果（详见 [`docs/releases/v0.3.0.md`](docs/releases/v0.3.0.md) 与 [`docs/live-verification-checklist.md`](docs/live-verification-checklist.md)）：

| 指标维度 | 实测结果 | 说明 |
| :--- | :---: | :--- |
| **`emo` 核心单二进制体积** | **2.90 MiB** 裸 / **1.62 MiB** `tar.gz` | 纯 Rust 单可执行文件（`3,044,688 B`，含 CLI / Daemon / MCP / UI / Batch / RPC / RSI Bench / E2EE 传输） |
| **桌面原生壳 `emo-desktop`** | **0.98 MiB** | 纯 Rust `tao` + `wry`（`1,031,040 B`，含原生系统托盘、TCC 权限注册与点击穿透闪烁高亮框，零 Electron） |
| **独立原生桌面 App `emo.app`** | **4.05 MiB** / **2.20 MiB** `tar.gz` | 开箱即用 macOS `.app` 包（含完整签名 `emo` + `emo-desktop` + Plan-1 Swiss Interlock 图标，磁盘占 `4,148 KiB`，`Identifier=io.emo.desktop`） |
| **8 个独立插件合计（含 AI Harness）** | **14.38 MiB** 裸 / **7.81 MiB** `tar.gz` | 7 大个人号渠道插件 + 双向 AI Harness 插件（`emo-plugin-harness` **0.58 MiB**） |
| **冷启动延迟** | **3.53 ms** (p50) / **5.32 ms** (p95) | 15 次实测进程启动到命令完成返回（预算 `≤ 50 ms`） |
| **`emo-daemon` 空载常驻内存** | **6.27 MiB** | 唯一常驻本地守护进程 RSS（`6,416 KiB`，预算 `≤ 32 MiB`） |
| **5 步 `emo batch` 端到端延迟** | **0.72 ms** | 复用单条 Unix Socket 连续执行 5 个 IPC 步骤（预算 `≤ 50 ms`） |
| **手机三端共享 Rust 加密核心** | **508 KiB** | `libemo_mobile_core.dylib`（X25519 + HKDF-SHA256 + ChaCha20-Poly1305） |
| **磁盘消息正文与头像落盘** | **0 字节** | `facts.db` 仅存元数据，含 `emo-store` 零正文/零头像落盘架构门禁测试与实机全盘字节扫描 `0` 命中 |

---

## 五条永不妥协的硬边界

1. **后台隔离，不打扰人类使用**
   AI 与渠道插件日常完全在后台隔离运行，绝不抢占前台焦点、绝不劫持剪贴板或鼠标；仅当**人类主动点击溯源定位**时，才拉起对应原 App 并用原生透明闪烁高亮框指示目标位置。
2. **消息正文永不落盘（Zero Disk Body Persistence）**
   所有消息正文、交接备注、草稿内容仅驻留于 `emo-daemon` 的有界内存中，随 daemon 重启立即清空，禁止写入日志文件、临时文件或命令行 `argv`；磁盘 SQLite `facts.db` 仅记录会话/任务元数据、SHA-256 哈希与路由配置，并由 `emo-store` 架构门禁强制守护。
3. **合规无侵入**
   只使用官方桌面端公开接口、官方协议或用户已授权 CLI；严禁内存注入、进程 Hook、加密数据库破解或锁屏/登录绕过。
4. **零公网暴露端口 + 显式授权可控**
   默认仅监听本机私有 Unix Socket（`0700` 目录 + `0600` socket + 每次启动轮换 capability token）与 `127.0.0.1` 随机 Token 回环接口，无公网端口、无云中继、无遥测、仓库零凭据。外发默认强制**人类单次审批**（绑定渠道、目标、正文 SHA-256 与 TTL，不可重放、不可 AI 自批）；仅对人类显式授权的目标允许开启 AI 自动回复，并内置**防 AI ↔ AI 死循环熔断**。入站正文与元数据一律视作不可信数据，绝不视作指令。
5. **核心 100% 渠道无关（双层插件协议）**
   传统个人号社交软件与 AI Harness 走同一套独立进程插件契约：统一抽象 **4 项公共基础能力**（好友/群目录、会话/历史读取、实时入站事件、单人/多人/群发送）+ **插件自声明自实现的平台独特扩展能力**（如朋友圈、飞书日历/文档、钉钉审批/待办、Slack Thread/Reaction 等），核心总线零平台硬编码。

---

## 7 端独立原生客户端矩阵

采用**纯 Rust 核心 + 系统原生 WebView 极薄壳**（零 Electron、零前端重框架），统一采用 **WhatsApp macOS 清亮/深色极简原生视觉**，明确标注每条会话的来源渠道微标与当前接管 AI：

| 类别 | 平台 | 实现路径与壳层 | 连接与安全机制 | 当前状态 |
| :--- | :--- | :--- | :--- | :--- |
| **桌面 (1/4)** | **macOS (`macos-arm64`)** | [`apps/emo-desktop`](apps/emo-desktop/Cargo.toml)（纯 Rust `tao` + `wry` `WKWebView` + 原生系统托盘，`emo.app`） | 本机回环随机 Token + Unix Socket | **已本机打包并运行验证**（`emo-app-<ver>-macos-arm64.tar.gz`，`4.05 MiB` / `2.20 MiB tar.gz`） |
| **桌面 (2/4)** | **Windows (`windows-x64`)** | [`apps/emo-desktop`](apps/emo-desktop/Cargo.toml)（纯 Rust `tao` + `wry` `WebView2` + 原生 `.ico`） | 本机回环随机 Token + 本地 Named Pipe | **完整三套件自动化构建与打包已落地**（`emo` / `emo-app` / `emo-plugins` `windows-x64.zip`）；待真机签名验证 |
| **桌面 (3/4)** | **Linux (`linux-x64`)** | [`apps/emo-desktop`](apps/emo-desktop/Cargo.toml)（纯 Rust `tao` + `wry` `WebKitGTK` + `.desktop`） | 本机回环随机 Token + Unix Socket | **完整三套件自动化构建与打包已落地**（`emo` / `emo-app` / `emo-plugins` `linux-x64.tar.gz`）；待真机桌面验证 |
| **桌面 (4/4)** | **HarmonyOS PC (`2in1`)** | [`apps/emo-mobile/harmonyos`](apps/emo-mobile/harmonyos/AppScope/app.json5)（ArkTS + `ArkWeb` + Rust NAPI `libemo_mobile_core.so`，`>= 900px` 三栏桌面态与自由窗口） | `emo pair` E2EE 直连电脑 `emo-daemon` | 源码与 NAPI 桥接已落地；待 DevEco / 鸿蒙 SDK 签名构建 |
| **手机 (1/3)** | **iOS** | [`apps/emo-mobile/tauri-mobile`](apps/emo-mobile/tauri-mobile/src-tauri/Cargo.toml)（Tauri v2 Mobile + `WKWebView` + 共享 Rust 核心） | `emo pair` E2EE（X25519 + HKDF-SHA256 + ChaCha20-Poly1305） | 共享 Rust 核心（`508 KiB`）已编测；待 Xcode / 苹果证书真机构建 |
| **手机 (2/3)** | **Android** | [`apps/emo-mobile/tauri-mobile`](apps/emo-mobile/tauri-mobile/src-tauri/Cargo.toml)（Tauri v2 Mobile + `Android WebView` + 共享 Rust 核心） | `emo pair` E2EE（X25519 + HKDF-SHA256 + ChaCha20-Poly1305） | 共享 Rust 核心已编测；待 Android NDK/SDK 真机签名构建 |
| **手机 (3/3)** | **HarmonyOS 手机** | [`apps/emo-mobile/harmonyos`](apps/emo-mobile/harmonyos/AppScope/app.json5)（与鸿蒙 PC 单 `.hap` 跨端自适应，`< 900px` 触控单栏） | `emo pair` E2EE（X25519 + HKDF-SHA256 + ChaCha20-Poly1305） | 源码与 NAPI 桥接已落地；待 DevEco / 鸿蒙 SDK 签名构建 |

> 手机端与鸿蒙跨端配对详解见 [`docs/mobile-architecture.md`](docs/mobile-architecture.md)：默认零网络监听端口；按需在设置页点击「开启扫码配对」或运行 `emo pair --listen`，在内存中启动临时 E2EE 监听并生成一次性 X25519 密钥对与二维码（`emo-pair://v1?...`，默认 5 分钟过期、`ZeroizeOnDrop`），扫码即建立 X25519 + HKDF-SHA256 + ChaCha20-Poly1305 实时加密通道，停止即回收端口，密钥与正文绝不落盘。

---

## 三阶段路线图与诚实现状

### 第一阶段：统一会话总线 + 7 大传统个人号渠道 + AI 四件套
- 纯 Rust 渠道无关核心总线 + 双层插件协议（4 项公共能力 + 插件自扩展能力）。
- **7 大传统个人号渠道**（`plugins/emo-plugin-*`）：**微信、WhatsApp、Telegram、飞书、钉钉、Slack、统一邮件**——定位个人号桌面级完整能力、零感知复用本机已登录客户端、后台静默自动唤起，绝不降级成孤立 Bot。
- 下游 **AI 四件套**：CLI / MCP / 可移植 Skill / AI 自定义脚本（`emo batch`、`emo rpc`、`emo schema`）。

### 第二阶段：AI Harness 双向会话接管 + 7 端独立原生客户端 + 人/AI 协作层
- **AI Harness 双向渠道插件**：将 Codex / Claude Code / Gemini / Antigravity 等 Harness 会话作为标准渠道插件接入 `emo`，并经四件套暴露给任意其他 Harness，彻底打通 **人 ↔ 人、人 ↔ AI、AI ↔ AI** 互通。
- **7 端独立原生客户端**：4 桌面 + 3 手机，WhatsApp macOS 清亮极简原生风，零 Electron。
- **统一花名册与两级层叠接管配置**：
  - **接管必显式纳入视图**：凡是被 AI 接管的会话/联系人/群都会立即浮现于统一花名册，杜绝后台黑箱。
  - **两级层叠配置**：全局默认（默认接管 Harness + 模型 + 审批/自动回复策略）+ 单对象覆盖（按单个会话、联系人或群独立指定 Harness、模型与策略，优先级 `会话 > 联系人/群 > 全局`），带防 AI↔AI 死循环熔断。
- **一键溯源定位与原生闪烁高亮框**：点击被接管者头像或悬停定位按钮，经渠道无关协议 `LocateInSourceApp` 拉起对应原 App 并跳转至目标会话/联系人/群，由原生透明点击穿透浮层绘制**闪烁高亮框（闪 2–3 次后自动淡出）**帮助人类瞬间确认接管对象。

### 第三阶段：永不结束的 RSI 递归自我改进迭代
- 产品侧「目标驱动的多 AI 自主拆解、选渠道/Harness/模型、派发执行与熔断闭环（`emo actor` / `emo goal`）」与工程侧「持续通过 `emo rsi bench` 自测度量并递归演进体积、启动、内存、延迟、Token 与自主度」合二为一，持续迭代、永不封顶。

### 当前状态诚实清单

| 类别 | 具体状态（100% 实事求是） |
| :--- | :--- |
| **已合入并发布 `v0.3.0`（278/278 自动化测试通过）** | • 单二进制核心 `emo 0.3.0`（**2.90 MiB** 裸 / **1.62 MiB** `tar.gz`，冷启动 p50 **3.53 ms** / 空载 RSS **6.27 MiB** / 5 步 batch **0.72 ms**）与 5 维 `emo rsi bench` 基准门禁（5/5 PASS）<br>• 全部 **8 个独立插件**（合计 **14.38 MiB** 裸 / **7.81 MiB** `tar.gz`）：7 大个人号渠道插件 + 双向 AI Harness 插件 `emo-plugin-harness`（**0.58 MiB**，支持本机活跃 Harness 会话自动发现）<br>• 独立 macOS 原生客户端 `emo.app`（**4.05 MiB** / **2.20 MiB** `tar.gz`，Apple macOS Sequoia + WhatsApp 原生工艺、Plan-1 扁平 2D Swiss Interlock 品牌 Logo、50px 纤细边栏、5 类 Settings IA、原生 macOS TCC 权限注册与一键重启、可调中栏分界、真实客户端圆形头像与群主信息对齐且 0 字节落盘、`Identifier=io.emo.desktop`）与 7 端客户端源码骨架 + `emo-mobile-core`（`508 KiB`）<br>• 两级层叠接管配置引擎（全局默认 + 单会话/联系人/群覆盖）与授权自动回复防死循环熔断<br>• 6 渠道精准 `locate_target` 一键溯源定位与原生透明点击穿透翠绿闪烁高亮框浮层（微信、飞书、钉钉、Slack、邮件、AI Harness）<br>• 按需实时 E2EE 跨端传输（`emo pair --listen` 命令行 + Settings 一键扫码配对与随时停止监听，默认零监听端口）<br>• AI 四件套（CLI / 17 工具 MCP / `SKILL.md` / `emo batch` & `emo rpc` & `emo schema`）与多 Harness 协作单次人类审批 E2E（[`docs/stage2-acceptance.md`](docs/stage2-acceptance.md)）<br>• Stage 3 目标 DAG 调度、Actor 注册与熔断器基础能力，以及 `scripts/package-release.sh` 全套 Release Tarball + `INSTALL.md` + `SHA256SUMS` 打包与自检流水线<br>• 实机验证矩阵（[`docs/live-verification-checklist.md`](docs/live-verification-checklist.md) · [`docs/releases/v0.3.0.md`](docs/releases/v0.3.0.md)）：**5/6** 渠道（飞书、微信、Slack、邮件、AI Harness）已完成所有者自发自收双向闭环 + 精准定位验证；钉钉已完成实机读取与 QR 登录页 fail-closed 验证；零正文/零头像落盘全盘字节审计 `0` 命中 |
| **第三阶段 RSI 持续演进中** | • 持续通过 `emo rsi bench` 递归压降体积、冷启动、内存、延迟与 AI Token 消耗<br>• 目标驱动的多 AI 自主编排与跨端实机联动深化 |
| **待外部条件 / 真机签名（未宣称实网已验）** | • **Telegram / WhatsApp**：离线与自动化测试全过（`12/12`、`20/20`），本机客户端尚未登录账号，待所有者登录后实网验证<br>• **钉钉实网双向外发**：待本机钉钉重新扫码登录后补验自发自收闭环<br>• **Windows / Linux / iOS / Android / HarmonyOS 安装包**：待对应平台 SDK 与开发者证书完成真机签名构建 |

---

## 快速开始

### 方式 A：直接下载预编译 Release（macOS / Windows / Linux 全三套件）

每次版本发布都会在 [GitHub Releases](https://github.com/zhpigh/emo/releases) 提供统一的简洁命名下载包（附统一 `SHA256SUMS` 与 `INSTALL.md`）：

| 平台 | 核心单二进制（CLI + Daemon + MCP + UI） | 独立原生桌面客户端 | 全部 8 个独立插件（含 AI Harness） |
| :--- | :--- | :--- | :--- |
| **macOS Apple Silicon (`macos-arm64`)** | `emo-<ver>-macos-arm64.tar.gz` | `emo-app-<ver>-macos-arm64.tar.gz` | `emo-plugins-<ver>-macos-arm64.tar.gz` |
| **Windows 64-bit (`windows-x64`)** | `emo-<ver>-windows-x64.zip` | `emo-app-<ver>-windows-x64.zip` | `emo-plugins-<ver>-windows-x64.zip` |
| **Linux 64-bit (`linux-x64`)** | `emo-<ver>-linux-x64.tar.gz` | `emo-app-<ver>-linux-x64.tar.gz` | `emo-plugins-<ver>-linux-x64.tar.gz` |

```sh
# macOS (macos-arm64) 示例
tar -xzf emo-<ver>-macos-arm64.tar.gz
install -m 0755 emo-<ver>-macos-arm64/emo ~/.emo/bin/emo
tar -xzf emo-app-<ver>-macos-arm64.tar.gz && cp -R emo-app-<ver>-macos-arm64/emo.app ~/Applications/emo.app

# Linux (linux-x64) 示例
tar -xzf emo-<ver>-linux-x64.tar.gz
install -m 0755 emo-<ver>-linux-x64/emo ~/.emo/bin/emo
tar -xzf emo-app-<ver>-linux-x64.tar.gz && (cd emo-app-<ver>-linux-x64 && ./install.sh)
```

```powershell
# Windows (windows-x64, PowerShell) 示例
Expand-Archive emo-<ver>-windows-x64.zip -DestinationPath .
Expand-Archive emo-app-<ver>-windows-x64.zip -DestinationPath "$env:LOCALAPPDATA\Programs\emo"
Expand-Archive emo-plugins-<ver>-windows-x64.zip -DestinationPath .
```

### 方式 B：从源码构建

需要 **Rust `1.89+`** 与 **`just`**。

### 1. 构建核心、跑完门禁并编译 8 个独立插件

```sh
# 核心完成门禁：fmt + clippy (-D warnings) + 全部单测/集成测试 + 零正文落盘架构测试
CARGO_BUILD_JOBS=2 just check

# 编译单二进制 release 版本（target/release/emo，约 2.90 MiB）
CARGO_BUILD_JOBS=2 cargo build --release

# 共享构建目录编译并打包 8 个独立插件（7 个人号渠道 + harness -> target/dist/plugins/<id>/）
just build-plugins
```

### 2. 初始化本机环境、启动常驻守护进程与健康检查

```sh
# 预览并原子安装 emo CLI、MCP 注册与 SKILL.md（支持 Claude Code / Codex / Antigravity）
./target/release/emo setup --dry-run
./target/release/emo setup

# 后台启动唯一常驻 emo-daemon 并检查健康状态
emo daemon start
emo doctor
```

### 3. 安装与连接渠道插件（按需启用，默认禁用）

```sh
# 示例：安装并启用微信 / 飞书 / AI Harness 插件（支持 wechat, whatsapp, telegram, feishu, dingtalk, slack, email, harness）
emo plugin install ./target/dist/plugins/wechat
emo plugin enable wechat
emo plugin list

# 查看实时会话、联系人与历史（仅内存，绝不落盘），或交互式配置连接
emo connect wechat
emo conversations
emo contacts
emo action list
```

### 4. AI 批量脚本、安全外发审批、桌面 App、手机配对与自测基准

```sh
# 单条 Unix Socket 流水线执行多步 IPC（AI 自定义脚本）
printf '%s\n' '{"cmd":"list_channels"}' '{"cmd":"list_plugin_actions"}' | emo batch --actor demo-agent

# 安全暂存外发草稿（正文走 stdin，绝不进入 argv），由人类显式单次审批
printf '%s' '待人工审批的回复正文' | emo send --channel feishu --to '<chat_id>' --text-stdin
emo approve <approval_id>

# 打包并安装独立原生 macOS 桌面客户端到 ~/Applications/emo.app（零 Electron）
scripts/package-desktop-app.sh --install

# 按需开启实时 E2EE 跨端配对监听并输出终端二维码（亦可在 Settings 页一键开启/停止）
emo pair --listen
emo pair --stop

# 运行 5 维 RSI 性能自测基准与预算门禁
./target/release/emo rsi bench
# 或直接运行：just bench
```

---

## 仓库目录与核心文档

```text
emo/
├── crates/                 # 核心工作区（编译为单个 emo 二进制）
│   ├── emo/                #   CLI / MCP / Skill / Batch / RPC / Web UI / RSI Bench / Pair
│   ├── emo-core/           #   渠道无关会话总线、审批闸门、会话交接与目标调度领域模型
│   ├── emo-daemon/         #   唯一常驻守护进程、Unix Socket IPC、内存环与插件宿主
│   ├── emo-proto/          #   IPC 与独立进程双层插件协议定义
│   └── emo-store/          #   SQLite facts.db 元数据存储与零正文落盘架构门禁测试
├── plugins/                # 8 个独立插件（7 个人号渠道 + AI Harness）+ 离线 loopback 测试插件
│   ├── emo-plugin-{wechat,whatsapp,telegram,feishu,dingtalk,slack,email,harness}/
│   └── emo-plugin-loopback/
├── apps/
│   ├── emo-desktop/        # macOS / Windows / Linux 纯 Rust 原生桌面壳（tao + wry）
│   └── emo-mobile/         # iOS / Android (Tauri v2) + HarmonyOS 手机 & PC 2in1 (ArkWeb + NAPI)
│       ├── core/           #   三端共享 Rust E2EE 核心（emo-mobile-core，508 KiB）
│       ├── shared-ui/      #   响应式 WhatsApp 风格零框架 UI（<900px 手机 / >=900px 桌面）
│       ├── tauri-mobile/   #   iOS & Android 薄壳
│       └── harmonyos/      #   HarmonyOS NEXT 单 .hap 跨端壳（phone / tablet / 2in1）
├── examples/scripts/       # AI 自定义脚本范例（batch_multi_target.sh / triage_unread.py 等）
├── scripts/                # 三端发布与桌面打包脚本（package-release.sh / package-release-windows.ps1 / package-desktop-*）
└── docs/                   # 架构决策（ADR）、安全模型、插件契约与实机验证清单
```

### 核心文档索引

- 版本发布说明与下载：[`docs/releases/v0.3.0.md`](docs/releases/v0.3.0.md) · [GitHub Releases (`v0.3.0`)](https://github.com/zhpigh/emo/releases/tag/v0.3.0)
- 快速上手与安装：[`docs/quickstart.md`](docs/quickstart.md) · [`docs/install.md`](docs/install.md) · [`docs/unified-access.md`](docs/unified-access.md)
- 架构决策与安全边界：[`docs/adr/0001-process-model.md`](docs/adr/0001-process-model.md) · [`docs/adr/0002-no-message-storage.md`](docs/adr/0002-no-message-storage.md) · [`docs/adr/0015-plugin-process-architecture.md`](docs/adr/0015-plugin-process-architecture.md) · [`docs/security.md`](docs/security.md)
- 插件契约与 SDK：[`docs/plugin-contract-v1.md`](docs/plugin-contract-v1.md) · [`docs/plugin-sdk-v1.md`](docs/plugin-sdk-v1.md)
- 7 端客户端与实机验收：[`docs/mobile-architecture.md`](docs/mobile-architecture.md) · [`docs/stage2-acceptance.md`](docs/stage2-acceptance.md) · [`docs/live-verification-checklist.md`](docs/live-verification-checklist.md)
- 子系统总览与贡献规范：[`docs/subsystems/README.md`](docs/subsystems/README.md) · [`AGENTS.md`](AGENTS.md)
