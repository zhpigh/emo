# Setup 歧义配置错误提示设计

## 范围和基线

本设计只描述集成批次落地后的实现，不改动这些共享实现文件。基线固定为提交 `2126acbca4b706acc9b8f1aa94319b6b18eef7b7`（Integration batch 13），该提交已包含共享实现，下文行号以它为准。实现前如基线已经前进，需要重新核对行号和接口签名，不要按旧版 `setup.rs` 直接改动。

目标是让 `emo setup` 在发现多个可能被 Harness 读取的配置层时提供足够的信息完成修复，同时继续 fail closed。所有 plan 和 apply 失败路径都必须在发生任何 Harness 或用户配置文件写入前返回，并明确说明 `emo did not modify any Harness or user config files.`

路径只能来自 Harness 官方默认路径或已经解析的官方 override。错误信息可以显示配置路径，不能显示配置内容、凭据、环境变量值中的其他敏感数据，不能把配置文件内容放入错误上下文。

## 当前错误分支

| 位置 | 触发来源 | 当前消息 |
| --- | --- | --- |
| `crates/emo-cli/src/setup.rs:396-398` | `plan` 中 `ambiguous_config_files` 返回一个或多个替代配置文件。当前代码只显示文件名，例如 Amp、OpenCode、Kilo。 | `{} config is ambiguous: multiple supported config files are present ({filenames}); remove or rename the inactive files before running setup` |
| `crates/emo-cli/src/setup.rs:450-452` | `plan` 中 `has_unsafe_config_layers` 发现 gptme 的 `config.runtime.toml` 或 `config.local.toml`。 | `{} config is ambiguous: sibling runtime/local config layers are present; remove or consolidate them before running setup` |
| `crates/emo-cli/src/setup.rs:689-691` | `apply` 重新校验后调用 `has_ambiguous_jsonc`，对 OpenCode、Amp 的 strict JSON/JSONC 冲突和 Kilo 的任意多文件冲突（包括两个严格 JSON）都套用同一句文案。当前代码只说明格式，不显示路径。 | `{} config is ambiguous: both strict JSON and JSONC files are present; remove or rename one before running setup` |
| `crates/emo-cli/src/setup.rs:700-702` | `apply` 重新校验后发现 gptme 的 sibling runtime/local layer。 | `{} config is ambiguous: sibling runtime/local config layers are present; remove or consolidate them before running setup` |

其中 `{}` 是 `report.harness.label` 或 `target.harness.label`。plan 的通用分支目前把 `ambiguous_config_files` 返回的绝对路径压缩成 basename，正是现场 OpenCode 错误缺少完整路径的原因。路径解析和冲突集合位于 `crates/emo-harness/src/capability.rs`：`config_path` 从第 123 行开始，`ambiguous_config_files` 从第 203 行（文档注释）开始，`has_unsafe_config_layers` 从第 265 行（文档注释）开始；它们不在 `registry.rs`。

apply 的 `has_ambiguous_jsonc` 只返回 bool，因此会把 Kilo 的两个严格 JSON 冲突误报成“both strict JSON and JSONC”。实现时 apply 必须和 plan 调用同一个共享 helper：helper 返回完整冲突列表及每个路径的格式分类，再按 Harness 选择模板。Kilo 的冲突一律使用下面的多文件模板，不论冲突文件是严格 JSON、JSONC 还是混合。

`ambiguous_config_files` 的语义需要在实现时保持。它返回的是主配置之外已存在的替代配置。OpenCode 的默认主文件是 `$HOME/.config/opencode/opencode.json`，其 JSONC sibling 是同目录下的 `opencode.jsonc`。设置 `EMO_OPENCODE_CONFIG_DIR` 后，主文件解析为 `<override>/opencode.json`，JSONC sibling 为 `<override>/opencode.jsonc`。因此 override 目录里只要存在 `opencode.jsonc` 就仍会触发歧义；override 目录必须为空或只含要管理的严格 `opencode.json`。该 override 是官方目录 override，不是凭据，也不应回显环境变量以外的内容。

Kilo 的注册表同样把主文件和同目录下的 `kilo.json`、`kilo.jsonc`、`config.json`、`opencode.json`、`opencode.jsonc` 作为可能冲突的全局候选。Kilo 的 exact-file 官方 override 是 `EMO_KILO_CONFIG_PATH`，它必须指向严格 JSON 文件（例如 `kilo.json`），不能指向 `.jsonc`；由于同目录候选仍会被检查，应把目标文件放进只含该文件的隔离目录再设置 override。Amp 当前没有官方 override。gptme 的 exact-file 官方 override 是 `EMO_GPTME_CONFIG_PATH`。

## 未修改声明的准确含义

plan 在返回错误前不写入任何文件。apply 则不同：它先调用 `verify_store_initialized`（打开 `$EMO_HOME/facts.db`），再调用 `acquire_setup_lock`（创建或打开 `$EMO_HOME/setup.lock`），然后才重新检查 Harness 配置歧义。因此错误信息不能声称“emo 没有修改任何文件”，应统一写成 `emo did not modify any Harness or user config files.`，即“没有修改任何 Harness 或用户配置文件”；这不表示 `$EMO_HOME` 没有变化，apply 期间 `setup.lock` 会被创建。

离线用例必须据此断言：apply 失败后，除既有的 `facts.db` 和新增的 `setup.lock` 外，`home` 中不应出现任何新条目，且所有 Harness fixture bytes 保持不变。plan 失败用例仍可断言 `home` 为空。

## 统一消息数据

落地时先在 `emo-harness` 暴露只包含路径和格式分类的诊断数据，避免在 `setup.rs` 重复猜测 Harness 规则。建议提供以下等价能力，具体结构名可按集成后的 API 风格调整。

- 返回主配置的解析绝对路径。
- 返回每个实际存在的冲突路径，并标记 `strict JSON`、`JSONC` 或 `runtime/local TOML`。对于 OpenCode 的 JSONC-only override，主路径仍作为“strict JSON target”返回并标记为 absent，这样用户能看到将被创建的第二个活动文件路径。
- 返回冲突路径对应的官方 override 名称及其语义。只返回变量名和已解析路径，不返回环境变量原始值、配置内容或凭据。
- 对 gptme 返回实际存在的 `config.runtime.toml` 和 `config.local.toml` 完整路径，而不是只有 `bool`。保留现有 `has_unsafe_config_layers` 供其他调用者使用，或者让它委托给新的路径返回方法。

`setup.rs` 应使用一个共享的错误构造 helper 供 plan 和 apply 调用。helper 的输入是 Harness label、主路径、完整冲突列表（路径加格式分类）、修复建议所需的官方 override 元数据，输出相同风格的 `anyhow` 错误。helper 必须按 Harness 选择模板：OpenCode/Amp 用 strict JSON 与 JSONC 模板，Kilo 用多文件模板，gptme 用 sibling layer 模板。这样 apply 重新发现冲突时不会回退到旧的短消息，也不会把 Kilo 的多文件冲突误标成 strict JSON 与 JSONC。

建议统一遵循下面的顺序。

1. 第一行指出 Harness 和歧义类型。
2. 后续行逐项列出完整路径及其角色。
3. 给出保留、移动或重命名的具体动作，并在适用时给出官方 override 变量名。
4. 最后一行固定写 `emo did not modify any Harness or user config files.`

多行错误可继续通过 `bail!` 返回。不要把完整路径拼成只显示 basename 的列表，也不要把用户配置内容放入错误。

## 消息模板

以下模板中的 `<...>` 是运行时替换项。路径使用解析后的绝对路径。模板中的英文是建议的产品文案，测试应锁定关键短语和路径，不要依赖整段字符串的空白布局。OpenCode 的 strict JSON/JSONC 模板和 gptme 模板这两处按约 80 列回绕，允许消息内出现换行。所有模板都保证 `move or rename` 同处一行，且固定句 `emo did not modify any Harness or user config files.` 独占最后一行，因此测试可以直接断言这两个片段，不需要先归一化空白。

### OpenCode 或 Amp 的 strict JSON 与 JSONC

当两个文件都存在时使用：

```text
<Label> config is ambiguous. Strict JSON: `<strict_path>`. JSONC:
`<jsonc_path>`. Keep exactly one active config: keep `<strict_path>` and
move or rename `<jsonc_path>`. Do not keep the JSONC file; if the strict
target is moved away, setup would create a new strict JSON file beside the
remaining JSONC. For OpenCode, an override directory must be empty or contain
only the strict `opencode.json` you want emo to manage; an `opencode.jsonc`
left there re-triggers this error. Set EMO_OPENCODE_CONFIG_DIR only to such a
directory, then rerun setup.
emo did not modify any Harness or user config files.
```

对于 OpenCode，`EMO_OPENCODE_CONFIG_DIR` 只能指向为空或只含所保留严格 JSON 的目录；不能保留 JSONC 后仅把 override 指向它所在目录，因为该目录中的 `opencode.jsonc` 会重新触发歧义。在默认路径下（没有 override），只保留 JSONC 并移走严格 JSON 也不会触发歧义：`capability.rs:222-232` 只在 strict target 已存在或存在 override 时才报告 JSONC，setup 随后会在 JSONC 旁边新建 strict 文件。因此这里不再建议保留 JSONC。对于 Amp，没有官方 override，应删去 override 句，并保留前一句的 move/rename 建议。这个模板明确指出 strict JSON 和 JSONC 各自的完整路径，也不会暗示 emo 已替用户选择文件。

当 OpenCode 只有 JSONC 文件且来自显式目录 override 时，现有 fail-closed 保护仍然需要保留，因为 setup 不能在用户已有 JSONC 旁边创建另一个活动文件。此时使用下面的变体，避免声称缺失的 strict JSON 已经存在：

```text
OpenCode config is ambiguous. JSONC: `<jsonc_path>`. The strict JSON target would be `<strict_path>`, but it is absent. Move or rename `<jsonc_path>` before setup creates `<strict_path>`, or set EMO_OPENCODE_CONFIG_DIR to a directory that is empty or contains only the strict `opencode.json` you want emo to manage, then rerun setup. Do not keep the JSONC in that directory: an `opencode.jsonc` under the override directory re-triggers this error.
emo did not modify any Harness or user config files.
```

如果主文件和 JSONC 都存在，不能使用这个单文件变体。

### Kilo 的多个支持文件

Kilo 的候选集合可能超过两个，不能只显示一个 alternate。使用逐项角色列表，例如：

```text
Kilo Code CLI config is ambiguous. Supported config files are present:
- Strict JSON: `<target_path>`
- JSONC: `<jsonc_path_1>`
- Strict JSON: `<json_path_2>`
Keep the one config file Kilo should use and move or rename every other listed file. Alternatively, move the intended strict JSON file to an isolated exact path and set EMO_KILO_CONFIG_PATH to that path before rerunning setup.
emo did not modify any Harness or user config files.
```

列表应只包含实际存在的文件。若主 target 是 JSONC-only 保护中的缺失路径，沿用 OpenCode 的 absent 说明，不把缺失路径列为已存在文件。Kilo 的 exact override 必须是严格 JSON 文件（例如 `kilo.json`），不能指向 `.jsonc`；列出的每个冲突文件都要保持原 bytes。

### gptme 的 runtime/local sibling layers

当主文件和一个或多个 sibling layer 存在时使用：

```text
gptme config is ambiguous. Main config: `<main_path>`. Runtime/local layer:
`<layer_path_1>`. Runtime/local layer: `<layer_path_2>`. Keep the main config
and move or rename every runtime/local layer, or consolidate the intended
settings into one file before rerunning setup. Alternatively, move the
intended main config to an isolated path and set EMO_GPTME_CONFIG_PATH to that
exact file.
emo did not modify any Harness or user config files.
```

只列出实际存在的 layer。主文件路径和每个 sibling 路径都必须是完整路径。`config.runtime.toml` 和 `config.local.toml` 的内容不能出现在错误中。

plan 和 apply 对同一种冲突必须使用同一模板。apply 可能在 plan 后才发现新出现的 sibling，错误中的路径应来自 apply 当时重新解析的当前文件系统状态。

## 离线 fixture 和断言方案

所有新增或修改的测试都加在既有的 `crates/emo-cli/tests/harness_setup.rs`，不新建测试文件，也不复制 fixture 框架。该文件在基线提交中已经包含 Amp、OpenCode、Kilo、gptme 的离线 fixture；本设计只原位改写断言并补充 apply 用例。fixture 使用 `tempfile::tempdir()`，不读取真实 `$HOME`，不连接网络，不需要任何 Harness 凭据。

### 要删除的冲突负向断言

以下既有断言要求错误消息不包含 fixture 路径，与本设计“显示完整路径”的目标直接冲突，必须删除并换成对应的完整路径正向断言（行号以基线 `crates/emo-cli/tests/harness_setup.rs` 为准）：

- Amp：`harness_setup.rs:251` 的 `!message.contains(user.path()...)`、`:255` 的 `!message.contains(amp.parent()...)`
- OpenCode JSONC-only override：`harness_setup.rs:352` 的 `!message.contains(user.path()...)`、`:355` 的 `!message.contains(config_dir...)`
- Kilo：`harness_setup.rs:408` 的 `!message.contains(user.path()...)`、`:412` 的 `!message.contains(kilo.parent()...)`

`!message.contains(home.path()...)`（例如 `harness_setup.rs:357`）仍可保留，因为 `$EMO_HOME` 不是 Harness 配置路径，也不应出现在消息里。上述删除只适用于这三个歧义用例；其他用例（例如 `harness_setup.rs:633` 的重复键用例和 `:919` 的 document root 用例）继续保留“消息不含 user 路径”的断言。

### OpenCode 两文件冲突

建议新增或改造一个专门测试，例如 `opencode_jsonc_ambiguity_reports_full_paths_and_remedy`。

1. 创建 `user` 和 `home` 临时目录。
2. 创建 `<fixture-user>/opencode-config/opencode.json` 和同目录的 `opencode.jsonc`。前者写入最小合法 strict JSON，后者写入包含注释的最小 JSONC。两个文件都保存写入前的 bytes。
3. 构造 `SetupOptions`，将 `config_overrides` 设置为 `[("EMO_OPENCODE_CONFIG_DIR", config_dir.clone())]`，`mcp_command` 使用当前测试可执行文件，`path_entries` 为空，`project_root` 为 `None`，`dry_run` 可设为 `false`。不设置真实凭据。
4. 调用 `plan(&options).unwrap_err()`，将错误格式化为 `format!("{error:#}")`。
5. 断言消息同时包含 `strict_path.display().to_string()` 和 `jsonc_path.display().to_string()`，并分别包含 `Strict JSON` 和 `JSONC`。断言消息包含 `Keep exactly one active config`，包含 `move or rename`，包含 `EMO_OPENCODE_CONFIG_DIR`，并包含 `emo did not modify any Harness or user config files.`。还要断言消息说明 override 目录只能为空或只含严格 `opencode.json`。
6. 断言严格 JSON 和 JSONC 的 bytes 都未变化，`home/GUIDE.md` 不存在，临时 `home` 没有 setup 写入物。按上一节删除“消息不包含临时 user 路径”和“不包含 `config_dir`”的负向断言。

这个 fixture 同时覆盖现场的默认行为模型。若要单独覆盖官方默认路径解析，可把 override 去掉并把文件放到 `user/.config/opencode/`，但不能在一个测试中依赖宿主机默认 HOME。

### OpenCode apply-time race

保留现有“JSONC-only override”测试以覆盖禁止创建第二个活动文件的行为，并把断言改为检查完整 strict target 路径、JSONC 路径、`EMO_OPENCODE_CONFIG_DIR`、override 目录限制和 `emo did not modify any Harness or user config files.`。另加一个 apply-time 测试，步骤如下：

1. 只创建 strict `opencode.json`，调用 `plan` 成功。测试先创建 `home/facts.db`，因为 `apply` 要求 store 已初始化。
2. 在调用 `apply` 前创建同目录 `opencode.jsonc`。
3. 断言 `apply` 返回的错误包含两个完整路径、`Strict JSON`、`JSONC`、move/rename 建议和未修改声明。
4. 断言 strict 文件、后来创建的 JSONC 文件和所有其他 Harness fixture 均保持原 bytes，且没有 `GUIDE.md`，没有 Harness 被标记为 configured。
5. 断言 `home` 中除既有的 `facts.db` 和新增的 `setup.lock` 外没有其他新文件。

这样能证明 apply 路径不会因为 plan 时没有冲突而绕过重新检查，也能证明错误返回在首个 Harness 写入之前发生。

### Kilo 和 Amp 的 apply-time 用例

apply 也必须按 Harness 使用正确模板，不能只覆盖 OpenCode 和 gptme。为两类冲突各加一个 apply-time 用例：

- Kilo：先创建 `home/facts.db`，只创建严格 JSON 目标（例如隔离目录中的 `kilo.json`）并成功 `plan`；在 `apply` 前创建同目录的另一个严格 JSON 候选（例如 `config.json`）。断言错误使用 Kilo 多文件模板，列出 target 和后来出现的 `config.json` 完整路径，包含 `move or rename every other listed file`、`EMO_KILO_CONFIG_PATH` 和未修改声明；不得出现 `both strict JSON and JSONC files are present`。断言所有 fixture bytes 未变，`home` 除 `facts.db` 与 `setup.lock` 外无新文件。
- Amp：先创建 `home/facts.db`，只创建 `settings.json` 并成功 `plan`；在 `apply` 前创建同目录 `settings.jsonc`。断言错误包含两个完整路径、`Strict JSON`、`JSONC`、move/rename 建议和未修改声明，且不包含 override 句（Amp 没有官方 override）。断言所有 fixture bytes 未变，`home` 除 `facts.db` 与 `setup.lock` 外无新文件。

### Amp 和 Kilo 计划路径

将已有的 Amp JSONC fixture 从只断言 `settings.jsonc` basename 改为断言主 `settings.json` 与 sibling `settings.jsonc` 的完整路径、角色标签、move/rename 建议和未修改声明。Amp fixture 不断言 override，因为 Amp 没有官方 location override。

保留或扩展 Kilo 的候选矩阵。每个 case 都应断言错误列出 target 和所有已创建 alternate 的完整路径，且包含“move or rename every other listed file”和 `EMO_KILO_CONFIG_PATH`。exact override case 必须使用严格 JSON 目标，并断言 `.jsonc` 不会被建议为 override 目标。每个 case 都应断言所有 fixture bytes 未改变，避免只验证错误文本。

### gptme sibling layers

将现有 `gptme_sibling_layers_abort_planning_before_any_write` 改为对 `config.runtime.toml`、`config.local.toml` 分别或同时造 fixture。断言消息包含：

- `gptme config is ambiguous`
- `Main config: <target full path>`
- 每个实际存在的 sibling 完整路径
- `move or rename every runtime/local layer` 或等价固定建议
- `EMO_GPTME_CONFIG_PATH`
- `emo did not modify any Harness or user config files.`

继续断言主文件、sibling 文件和其他已存在 Harness 配置保持原 bytes，且 `home` 没有新写入。

将现有 `gptme_sibling_layers_appearing_after_planning_abort_apply_before_writes` 的断言同步到同一模板。该测试的两个 layer case 必须继续覆盖 runtime 和 local 两种文件名。apply 用例先创建 `home/facts.db`，失败后断言 `home` 中除 `facts.db` 和新增的 `setup.lock` 外没有其他新文件。

## 集成后实施清单

1. 在基线 `2126acbca4b706acc9b8f1aa94319b6b18eef7b7` 的 `crates/emo-harness` 中确认 `config_path`（123）、`ambiguous_config_files`（203）和 `has_unsafe_config_layers`（265），核对 OpenCode、Amp、Kilo、gptme 的官方默认路径及 override 变量。
2. 在 `emo-harness` 增加只返回路径与分类的诊断接口，或在现有接口上补充路径返回能力。不要让 `setup.rs` 通过 basename 或独立硬编码规则猜路径。
3. 在 `crates/emo-cli/src/setup.rs` 增加 plan/apply 共用的 ambiguity error helper，输入解析后的完整路径和完整冲突列表，按 Harness 选择模板，并统一追加 `emo did not modify any Harness or user config files.`。
4. 替换 `setup.rs:396-398` 的 basename 列表。主路径来自 `report.config_path`，alternate 路径来自 Harness 诊断数据。
5. 替换 `setup.rs:450-452`，列出当前存在的 gptme runtime/local 完整路径，并给出保留、移动、重命名或 `EMO_GPTME_CONFIG_PATH` 建议。
6. 替换 `setup.rs:689-691`，使用与 plan 完全相同的 helper 和模板，而不是 `has_ambiguous_jsonc` 的 bool 分支。OpenCode/Amp 用 strict JSON/JSONC 模板，Kilo 用多文件模板；处理 apply 时新出现的 JSONC、两个严格 JSON 和 JSONC-only override 状态。
7. 替换 `setup.rs:700-702`，使用与 plan 完全相同的 gptme sibling 模板。
8. 更新 `crates/emo-cli/tests/harness_setup.rs` 中 Amp、OpenCode、Kilo 和 gptme 的离线 fixture，并补 Kilo 与 Amp 的 apply-time 用例。所有路径断言使用 fixture 变量的 `display()` 结果，不写入本机绝对路径或凭据。
9. 为每个 plan/apply 失败测试保留 bytes 和无写入断言。apply 用例断言除 `setup.lock` 外无新文件。测试错误信息时锁定 Harness label、完整路径、角色和关键处理建议，允许文案换行但不要只断言一个泛化的 `ambiguous`。
10. 用 `git diff --check` 检查设计和后续改动。实现阶段完成前由协调者在批次落地后的集成工作树运行仓库要求的 `just check`，本设计阶段不运行本地重活。

## 预期结果

用户遇到 OpenCode 歧义时会看到两个可定位的完整路径，知道哪个文件是 strict JSON、哪个文件是 JSONC，知道移动或重命名哪一个，以及非默认目录应使用的官方 override；override 目录只能为空或只含严格 `opencode.json`。用户遇到 gptme sibling layer 时会看到主文件和每个 overlay 的完整路径，并得到合并或迁移建议。所有失败消息都会说明 emo 没有修改任何 Harness 或用户配置文件，plan 和 apply 的行为保持一致。
