# Setup 歧义配置错误提示设计

## 范围和基线

本设计只描述集成批次落地后的实现，不修改当前尚未合入的共享实现文件。行号以当前集成分支 `integrate/approved-batch-13` 的文件内容为准。当前工作树处于该批次合入前的版本，因此实现前需要重新核对行号和接口签名，不要按本分支旧版 `setup.rs` 直接改动。

目标是让 `emo setup` 在发现多个可能被 Harness 读取的配置层时提供足够的信息完成修复，同时继续 fail closed。所有 plan 和 apply 失败路径都必须在发生任何 setup 写入前返回，并明确说明 `emo did not modify any files.`

路径只能来自 Harness 官方默认路径或已经解析的官方 override。错误信息可以显示配置路径，不能显示配置内容、凭据、环境变量值中的其他敏感数据，不能把配置文件内容放入错误上下文。

## 当前错误分支

| 位置 | 触发来源 | 当前消息 |
| --- | --- | --- |
| `crates/emo-cli/src/setup.rs:396-398` | `plan` 中 `ambiguous_config_files` 返回一个或多个替代配置文件。当前代码只显示文件名，例如 Amp、OpenCode、Kilo。 | `{} config is ambiguous: multiple supported config files are present ({filenames}); remove or rename the inactive files before running setup` |
| `crates/emo-cli/src/setup.rs:450-452` | `plan` 中 `has_unsafe_config_layers` 发现 gptme 的 `config.runtime.toml` 或 `config.local.toml`。 | `{} config is ambiguous: sibling runtime/local config layers are present; remove or consolidate them before running setup` |
| `crates/emo-cli/src/setup.rs:690-692` | `apply` 重新校验后发现 OpenCode 或其他 JSON/JSONC 歧义。当前代码只说明格式，不显示路径。 | `{} config is ambiguous: both strict JSON and JSONC files are present; remove or rename one before running setup` |
| `crates/emo-cli/src/setup.rs:700-702` | `apply` 重新校验后发现 gptme 的 sibling runtime/local layer。 | `{} config is ambiguous: sibling runtime/local config layers are present; remove or consolidate them before running setup` |

其中 `{}` 是 `report.harness.label` 或 `target.harness.label`。plan 的通用分支目前把 `ambiguous_config_files` 返回的绝对路径压缩成 basename，正是现场 OpenCode 错误缺少完整路径的原因。路径解析和冲突集合目前位于 `crates/emo-harness/src/registry.rs:123-161`、`203-255` 和 `265-273`。

`ambiguous_config_files` 的语义需要在实现时保持。它返回的是主配置之外已存在的替代配置。OpenCode 的默认主文件是 `$HOME/.config/opencode/opencode.json`，其 JSONC sibling 是同目录下的 `opencode.jsonc`。设置 `EMO_OPENCODE_CONFIG_DIR` 后，主文件解析为 `<override>/opencode.json`，JSONC sibling 为 `<override>/opencode.jsonc`。该 override 是官方目录 override，不是凭据，也不应回显环境变量以外的内容。

Kilo 的注册表同样把主文件和同目录下的 `kilo.json`、`kilo.jsonc`、`config.json`、`opencode.json`、`opencode.jsonc` 作为可能冲突的全局候选。Kilo 的 exact-file 官方 override 是 `EMO_KILO_CONFIG_PATH`。Amp 当前没有官方 override。gptme 的 exact-file 官方 override 是 `EMO_GPTME_CONFIG_PATH`。

## 统一消息数据

落地时先在 `emo-harness` 暴露只包含路径和格式分类的诊断数据，避免在 `setup.rs` 重复猜测 Harness 规则。建议提供以下等价能力，具体结构名可按集成后的 API 风格调整。

- 返回主配置的解析绝对路径。
- 返回每个实际存在的冲突路径，并标记 `strict JSON`、`JSONC` 或 `runtime/local TOML`。对于 OpenCode 的 JSONC-only override，主路径仍作为“strict JSON target”返回并标记为 absent，这样用户能看到将被创建的第二个活动文件路径。
- 返回冲突路径对应的官方 override 名称及其语义。只返回变量名和已解析路径，不返回环境变量原始值、配置内容或凭据。
- 对 gptme 返回实际存在的 `config.runtime.toml` 和 `config.local.toml` 完整路径，而不是只有 `bool`。保留现有 `has_unsafe_config_layers` 供其他调用者使用，或者让它委托给新的路径返回方法。

`setup.rs` 应使用一个共享的错误构造 helper 供 plan 和 apply 调用。helper 的输入是 Harness label、主路径、冲突项、修复建议所需的官方 override 元数据，输出相同风格的 `anyhow` 错误。这样 apply 重新发现冲突时不会回退到旧的短消息。

建议统一遵循下面的顺序。

1. 第一行指出 Harness 和歧义类型。
2. 后续行逐项列出完整路径及其角色。
3. 给出保留、移动或重命名的具体动作，并在适用时给出官方 override 变量名。
4. 最后一行固定写 `emo did not modify any files.`

多行错误可继续通过 `bail!` 返回。不要把完整路径拼成只显示 basename 的列表，也不要把用户配置内容放入错误。

## 消息模板

以下模板中的 `<...>` 是运行时替换项。路径使用解析后的绝对路径。模板中的英文是建议的产品文案，测试应锁定关键短语和路径，不要依赖整段字符串的空白布局。

### OpenCode 或 Amp 的 strict JSON 与 JSONC

当两个文件都存在时使用：

```text
<Label> config is ambiguous. Strict JSON: `<strict_path>`. JSONC: `<jsonc_path>`. Keep exactly one active config. Keep `<strict_path>` and move or rename `<jsonc_path>`, or keep `<jsonc_path>` and move or rename `<strict_path>`. If the retained config is in a non-default directory, set `<official_override>=<directory>` and rerun setup. emo did not modify any files.
```

对于 OpenCode，`<official_override>` 是 `EMO_OPENCODE_CONFIG_DIR`，`<directory>` 是包含所保留文件的目录。对于 Amp，没有官方 override，应删去 override 句，并保留前一句的 move/rename 建议。这个模板明确指出 strict JSON 和 JSONC 各自的完整路径，也不会暗示 emo 已替用户选择文件。

当 OpenCode 只有 JSONC 文件且来自显式目录 override 时，现有 fail-closed 保护仍然需要保留，因为 setup 不能在用户已有 JSONC 旁边创建另一个活动文件。此时使用下面的变体，避免声称缺失的 strict JSON 已经存在：

```text
OpenCode config is ambiguous. JSONC: `<jsonc_path>`. The strict JSON target would be `<strict_path>`, but it is absent. Move or rename `<jsonc_path>` before setup creates `<strict_path>`, or set EMO_OPENCODE_CONFIG_DIR to an isolated directory that contains the config you want emo to manage, then rerun setup. emo did not modify any files.
```

如果主文件和 JSONC 都存在，不能使用这个单文件变体。

### Kilo 的多个支持文件

Kilo 的候选集合可能超过两个，不能只显示一个 alternate。使用逐项角色列表，例如：

```text
Kilo Code CLI config is ambiguous. Supported config files are present:
- Strict JSON: `<target_path>`
- JSONC: `<jsonc_path_1>`
- Strict JSON: `<json_path_2>`
Keep the one config file Kilo should use and move or rename every other listed file. Alternatively, move the intended file to an isolated exact path and set EMO_KILO_CONFIG_PATH to that path before rerunning setup. emo did not modify any files.
```

列表应只包含实际存在的文件。若主 target 是 JSONC-only 保护中的缺失路径，沿用 OpenCode 的 absent 说明，不把缺失路径列为已存在文件。

### gptme 的 runtime/local sibling layers

当主文件和一个或多个 sibling layer 存在时使用：

```text
gptme config is ambiguous. Main config: `<main_path>`. Runtime/local layer: `<layer_path_1>`. Runtime/local layer: `<layer_path_2>`. Keep the main config and move or rename every runtime/local layer, or consolidate the intended settings into one file before rerunning setup. Alternatively, move the intended main config to an isolated path and set EMO_GPTME_CONFIG_PATH to that exact file. emo did not modify any files.
```

只列出实际存在的 layer。主文件路径和每个 sibling 路径都必须是完整路径。`config.runtime.toml` 和 `config.local.toml` 的内容不能出现在错误中。

plan 和 apply 对同一种冲突必须使用同一模板。apply 可能在 plan 后才发现新出现的 sibling，错误中的路径应来自 apply 当时重新解析的当前文件系统状态。

## 离线 fixture 和断言方案

测试放在集成批次已经落地的 `crates/emo-cli/tests/harness_setup.rs`。当前分支没有这个测试文件，不能为了本设计提前复制或改造它。fixture 使用 `tempfile::tempdir()`，不读取真实 `$HOME`，不连接网络，不需要任何 Harness 凭据。

### OpenCode 两文件冲突

建议新增或改造一个专门测试，例如 `opencode_jsonc_ambiguity_reports_full_paths_and_remedy`。

1. 创建 `user` 和 `home` 临时目录。
2. 创建 `<fixture-user>/opencode-config/opencode.json` 和同目录的 `opencode.jsonc`。前者写入最小合法 strict JSON，后者写入包含注释的最小 JSONC。两个文件都保存写入前的 bytes。
3. 构造 `SetupOptions`，将 `config_overrides` 设置为 `[("EMO_OPENCODE_CONFIG_DIR", config_dir.clone())]`，`mcp_command` 使用当前测试可执行文件，`path_entries` 为空，`project_root` 为 `None`，`dry_run` 可设为 `false`。不设置真实凭据。
4. 调用 `plan(&options).unwrap_err()`，将错误格式化为 `format!("{error:#}")`。
5. 断言消息同时包含 `strict_path.display().to_string()` 和 `jsonc_path.display().to_string()`，并分别包含 `Strict JSON` 和 `JSONC`。断言消息包含 `Keep exactly one active config`，包含 `move or rename`，包含 `EMO_OPENCODE_CONFIG_DIR`，并包含 `emo did not modify any files.`。
6. 断言严格 JSON 和 JSONC 的 bytes 都未变化，`home/GUIDE.md` 不存在，临时 `home` 没有 setup 写入物。不要再断言“消息不包含临时 user 路径”，因为本设计要求完整显示配置路径。

这个 fixture 同时覆盖现场的默认行为模型。若要单独覆盖官方默认路径解析，可把 override 去掉并把文件放到 `user/.config/opencode/`，但不能在一个测试中依赖宿主机默认 HOME。

### OpenCode apply-time race

保留现有“JSONC-only override”测试以覆盖禁止创建第二个活动文件的行为，并把断言改为检查完整 strict target 路径、JSONC 路径、`EMO_OPENCODE_CONFIG_DIR` 和 `emo did not modify any files.`。另加一个 apply-time 测试，步骤如下：

1. 只创建 strict `opencode.json`，调用 `plan` 成功。
2. 在调用 `apply` 前创建同目录 `opencode.jsonc`。
3. 断言 `apply` 返回的错误包含两个完整路径、`Strict JSON`、`JSONC`、move/rename 建议和未修改声明。
4. 断言 strict 文件、后来创建的 JSONC 文件和所有其他 Harness fixture 均保持原 bytes，且没有 `GUIDE.md`，没有 Harness 被标记为 configured。

这样能证明 apply 路径不会因为 plan 时没有冲突而绕过重新检查，也能证明错误返回在首个写入之前发生。

### Amp 和 Kilo 计划路径

将已有的 Amp JSONC fixture 从只断言 `settings.jsonc` basename 改为断言主 `settings.json` 与 sibling `settings.jsonc` 的完整路径、角色标签、move/rename 建议和未修改声明。Amp fixture 不断言 override，因为 Amp 没有官方 location override。

保留或扩展 Kilo 的候选矩阵。每个 case 都应断言错误列出 target 和所有已创建 alternate 的完整路径，且包含“move or rename every other listed file”和 `EMO_KILO_CONFIG_PATH`。每个 case 都应断言所有 fixture bytes 未改变，避免只验证错误文本。

### gptme sibling layers

将现有 `gptme_sibling_layers_abort_planning_before_any_write` 改为对 `config.runtime.toml`、`config.local.toml` 分别或同时造 fixture。断言消息包含：

- `gptme config is ambiguous`
- `Main config: <target full path>`
- 每个实际存在的 sibling 完整路径
- `move or rename every runtime/local layer` 或等价固定建议
- `EMO_GPTME_CONFIG_PATH`
- `emo did not modify any files.`

继续断言主文件、sibling 文件和其他已存在 Harness 配置保持原 bytes，且 `home` 没有新写入。

将现有 `gptme_sibling_layers_appearing_after_planning_abort_apply_before_writes` 的断言同步到同一模板。该测试的两个 layer case 必须继续覆盖 runtime 和 local 两种文件名。

## 集成后实施清单

1. 在批次合入后的 `crates/emo-harness` 中确认 `config_path`、`ambiguous_config_files` 和 sibling layer 实现，核对 OpenCode、Amp、Kilo、gptme 的官方默认路径及 override 变量。
2. 在 `emo-harness` 增加只返回路径与分类的诊断接口，或在现有接口上补充路径返回能力。不要让 `setup.rs` 通过 basename 或独立硬编码规则猜路径。
3. 在 `crates/emo-cli/src/setup.rs` 增加 plan/apply 共用的 ambiguity error helper，输入解析后的完整路径，统一追加 `emo did not modify any files.`。
4. 替换 `setup.rs:396-398` 的 basename 列表。主路径来自 `report.config_path`，alternate 路径来自 Harness 诊断数据。
5. 替换 `setup.rs:450-452`，列出当前存在的 gptme runtime/local 完整路径，并给出保留、移动、重命名或 `EMO_GPTME_CONFIG_PATH` 建议。
6. 替换 `setup.rs:690-692`，使用与 plan 完全相同的 strict JSON/JSONC 模板。处理 apply 时新出现的 JSONC 和 JSONC-only override 两种状态。
7. 替换 `setup.rs:700-702`，使用与 plan 完全相同的 gptme sibling 模板。
8. 更新 `crates/emo-cli/tests/harness_setup.rs` 中 Amp、OpenCode、Kilo 和 gptme 的离线 fixture。所有路径断言使用 fixture 变量的 `display()` 结果，不写入本机绝对路径或凭据。
9. 为每个 plan/apply 失败测试保留 bytes 和无写入断言。测试错误信息时锁定 Harness label、完整路径、角色和关键处理建议，允许文案换行但不要只断言一个泛化的 `ambiguous`。
10. 用 `git diff --check` 检查设计和后续改动。实现阶段完成前由协调者在批次落地后的集成工作树运行仓库要求的 `just check`，本设计阶段不运行本地重活。

## 预期结果

用户遇到 OpenCode 歧义时会看到两个可定位的完整路径，知道哪个文件是 strict JSON、哪个文件是 JSONC，知道移动或重命名哪一个，以及非默认目录应使用的官方 override。用户遇到 gptme sibling layer 时会看到主文件和每个 overlay 的完整路径，并得到合并或迁移建议。所有失败消息都会说明 emo 没有修改任何文件，plan 和 apply 的行为保持一致。
