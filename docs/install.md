# Install and onboard local Harnesses

emo is one resident daemon plus one stateless MCP/CLI entry point. Setting it
up should be one command, not one integration per social platform.

## The one command

From a source checkout with Rust 1.89+ and `just` installed:

```sh
just install
```

`just install` builds the workspace in release mode and runs:

```sh
emo setup
```

`just install` leaves the binaries in `target/release`. The generated Harness
configs point at the absolute `emo-mcp` path, so no `PATH` change is required.
To use `emo` interactively, add `target/release` to `PATH`, for example:

```sh
export PATH="$PWD/target/release:$PATH"
```

`just install` builds the executables but does not install channel plugins. The
first runtime plugin profile contains Feishu, WeCom, and Codex. Build reviewable
local packages and install the ones you want:

```sh
just plugin-packages
emo plugin install ./target/plugin-packages/feishu
emo plugin install ./target/plugin-packages/wecom
emo plugin install ./target/plugin-packages/codex
emo-daemon stop
emo plugin enable feishu     # only after setting credentials and reviewing the manifest
emo plugin enable codex
emo setup
```

Packages install disabled. Enable, disable, and remove all require the daemon to
be stopped. Start the daemon after enabling the desired plugins. See
[plugin lifecycle](plugins/lifecycle.md).

`just plugin-packages` refuses to write into an existing `target/plugin-packages`,
so it fails on a machine that already built the packages. Use
`just plugin-packages-rebuild` to regenerate a directory that holds only the
packaged plugins; it refuses a directory that holds anything else.

### Upgrading from a previous release

Upgrade the core binaries in place; the home directory is reused, so already
installed plugin packages stay on disk. An installed package keeps the manifest
it was built with, including its `core_compatibility` range: installing copies
the manifest verbatim and never rewrites it. An upgrade does not rewrite it
either. So if that range does not cover the new core version, the package
becomes **incompatible with the running core**.

That is what happens to a package built for `0.1.0` and then upgraded in place.
It still declares `0.1.0..=0.1.0`, which excludes the `0.2.0` core, so the
channel it provides stops loading after the upgrade. The protocol and host API
versions did not change between the two releases, so the old package is still
wire-compatible, but wire compatibility is not what decides loading: the
declared range is.

An incompatible package is not a broken package. It stays installed and
visible, and the daemon still starts:

- It is not loaded. It never becomes an available channel and no child process
  is spawned for it.
- `emo plugin list` shows it marked `incompatible-with-this-core`, and
  `emo plugin info <id>` reports `core_compatible: false`.
- `emo plugin enable <id>` is rejected, because enabling revalidates the
  manifest.

To bring the plugin back, stop the daemon, remove the stale package, and
install a package built for the new core version:

```sh
emo-daemon stop
emo plugin disable <id>     # disable does not revalidate the manifest
emo plugin remove <id>      # remove requires the package to be disabled
just plugin-packages-rebuild
emo plugin install ./target/plugin-packages/<id>
emo plugin enable <id>
```

`just plugin-packages-rebuild` regenerates `target/plugin-packages`. The
packaging script refuses to overwrite an existing output directory, on
purpose: it must never replace a package you already reviewed and installed.
`--rebuild` is the explicit regeneration intent, and it replaces the directory
only when it holds nothing but the packages the script produces. A directory an
earlier release of the script created has exactly that layout, so the rebuild
works on a machine whose packages were built before this script grew an
ownership marker. A directory holding anything else — operator notes, a
foreign package — is refused and left untouched. A plain `just plugin-packages`
keeps failing on an existing output directory, so use the rebuild recipe when
the packages were built before.

That recipe builds the three first-party packages only: `feishu`, `wecom`,
and `codex`. So `<id>` above is one of those three. The Harness adapter
descriptors under `packaging/harness-adapters/` are planning metadata and
have no packaging script, so no installable package is produced for them by
this step.

The packages this release builds declare the cores they work with:

- The `feishu` and `wecom` channel packages declare `0.1.0..=0.2.0`. They only
  speak the plugin protocol and depend on no core command, so a package built
  from this release loads on a `0.1.0` core as well as on a `0.2.0` core.
- The `codex` package declares `0.2.0..=0.2.0`. It installs a Codex Skill that
  names the `access-guide` CLI command, which only the `0.2.0` core provides,
  so it must not claim support for an older core.
- The Harness adapter descriptors declare `0.1.0..=0.2.0`.

These ranges describe the packages you build or reinstall from this release.
They do not widen a package that is already on disk: reinstalling is what
replaces the stale manifest with one that covers the running core. See
[plugin lifecycle](plugins/lifecycle.md#upgrading-the-core-with-packages-already-installed).

If `emo` is already on `PATH` (or you invoke the release binary directly),
`emo setup` is the one command. Preview it without touching files:

```sh
emo setup --dry-run
```

### Excluding one client

`emo setup` writes every detected Harness it supports. To leave a client out
of a run, name its adapter id with `--skip-harness`:

```sh
emo setup --skip-harness codex
emo setup --skip-harness codex --skip-harness cursor
```

A skipped client is not detected at all: its config is never read and never
written, and it receives no skill file. That means a malformed or ambiguous
config for an excluded client cannot block the run — the run reports the
client as skipped and continues with the others. The run prints
`skipped <client>: excluded for this run` for each excluded client.

An unknown adapter id fails the run rather than silently doing nothing. Use
`emo harness list` for the supported ids.

### Ambiguous clients

When a detected client's config is ambiguous — for example both
`opencode.json` and `opencode.jsonc` are present, a Kilo install has more than
one supported global filename, or a gptme runtime/local sibling layer exists —
`emo setup` does not guess which file the client will read. By default it
isolates that client: the files are left byte-for-byte unchanged, the run
prints `skipped <client>: ambiguous config: ...; left unchanged`, and every
healthy client is still configured.

Pass `--strict` to stop the whole run with a diagnostic before **any** file
is written. This also applies when Google Antigravity's user config already
contains a different `emo` entry: by default setup reports and skips that
client; with `--strict` the whole run fails. Setup never overwrites the entry.
A dry run can compare a known absolute `emo-mcp` path even before installation.
Without a known path, it reports the Antigravity comparison as `UNVERIFIED`;
applying still requires an executable.
Antigravity's missing or empty config still needs official UI initialization;
setup skips it even with `--strict` and never creates it. A client excluded
with `--skip-harness` is never inspected, so it cannot trigger these checks.

## Checking a release package

A usable release ships all three binaries: `emo` (the CLI and install
helper), `emo-mcp` (the stateless MCP server) and `emo-daemon` (the resident
daemon). `emo setup` resolves `emo-mcp` and `emo-daemon` next to the running
`emo` binary or on `PATH`, so a package missing either one cannot complete
onboarding — it fails the `emo-mcp` or `emo-daemon` prerequisite check.

Check a built directory or archive before publishing it:

```sh
scripts/dev/check-release-package.sh --build-dir target/release  # build preflight only
scripts/dev/check-release-package.sh dist/emo                  # exact package contents
scripts/dev/check-release-package.sh dist/emo-0.2.0.tar.gz
scripts/dev/check-release-package.sh dist/emo-0.2.0.tar.gz --json
```

The default check requires exactly three sibling regular Unix executables, with no
extra files, links or ambiguous paths. It accepts a staged directory (flat or
`bin/`), an ordinary USTAR/GNU tar (optionally gzip, bzip2 or xz compressed), or
a Unix-mode ZIP with the same layout, optionally inside one archive wrapper.
Extension headers and special metadata are not part of the release format. The
checker reads archive headers and streams data without extracting or running
anything. Use physical paths, not symlinks or `..`. A Cargo build directory
normally contains extra files: `--build-dir` checks only the named build inputs
and **does not** certify a directory for distribution.

Distinguish the two failure modes before filing a defect:

- **Packaging defect** — the built artifact really lacks a binary. The check
  reports it, and the packaging step must ship the missing binary.
- **Incomplete local build** — the artifact is fine but the local build never
  produced every binary, for example because a workspace member failed to
  compile, a `--package` filter selected one crate, or a stale `target/`
  predates a workspace change. The build must be re-run for the whole
  workspace (`cargo build --release --workspace`) and the check repeated.

The check is wired into the real build flow, not only synthetic layout tests:

- `just install` runs `cargo build --release --workspace`, checks
  `target/release` with this script, and only then runs `emo setup`.
- `just package` builds the real workspace, stages `dist/emo/` and
  `dist/emo.tar.gz` with `scripts/dev/package-release.sh`, and checks both. It
  requires **both output names to be absent**. For another build, choose a fresh
  name (e.g. `just package dist/emo-next`); an existing directory or archive is
  never cleared or overwritten. The packager copies file bytes only, not macOS
  resource forks or extended attributes. It never publishes a release.
- `just release-package-test` exercises the real staging and checking scripts
  with synthetic executables, including refused layouts and preserved outputs;
  it never builds or runs a real emo binary.

A dry run writes nothing and does not start the daemon, so it reports
`EMO_HOME` as `UNVERIFIED` and labels any generic MCP recipe as a candidate.
It prints every planned destination and the entry **field names** it would set
(`planned writes (dry run; no files written): ... fields: ... (values
omitted)`), but never echoes a field value, the `emo-mcp` path, `EMO_HOME`, or
a credential. The `$EMO_HOME/GUIDE.md` destination is shown symbolically for
the same reason. Run without `--dry-run` to prove the store and MCP handshake
before relying on the recipe.

### Config-only installs

`emo setup --config-only` writes the Harness configs and the guide without
starting, pinging, or stopping the resident daemon or launching `emo-mcp`.
Setup initializes the task-fact store itself under the setup lock, so the
configs point at a home that the daemon can open later. The written configs
are **unverified**, not ready to use. Rerun ordinary `emo setup` with the
matching binaries before connecting a Harness.

`emo setup` is non-interactive and idempotent: rerunning it rewrites only files
whose content changed, preserves unrelated JSON/TOML settings, and keeps
comments in the Codex, Open Interpreter and gptme TOML configs and the Continue,
Hermes and Goose YAML configs. It exits nonzero with a diagnostic when a
prerequisite, daemon start, or MCP handshake fails, or when `--strict` meets an
ambiguous client or an Antigravity user-entry conflict; in that case it does
not report the Harnesses as configured or write any Harness config. Without
`--strict`, those clients are isolated and the remaining clients are written.

## What `emo setup` does

1. **Plans without writing** — reads every detected Harness config and computes
   all new file contents first. Malformed JSON/TOML/YAML, duplicate JSON/YAML
   mapping keys (using consumer-equivalent YAML 1.1 identities for Hermes), or
   unsupported Hermes mapping keys abort before any file is changed, except
   that Antigravity's invalid user config is skipped without writing it.
2. **Checks prerequisites** — Unix platform, an executable `emo-mcp` at an
   absolute path, and a usable `EMO_HOME`. MCP selection uses `EMO_MCP_BIN`
   first, then an executable beside `emo`, then `PATH`. Relative commands
   are rejected rather than resolved differently by setup and the Harness.
3. **Detects documented user-scope adapters** — uses the evidence below, never a guessed config or an executable probe.
4. **Verifies the daemon and the selected MCP command** — requires a compatible
   daemon for the same home, starting `emo-daemon` if none is answering. It
   launches the exact command planned for registration. MCP `initialize` must
   declare `wechat_detection_only_v1` under the experimental capability
   `emo.desktopContract`, and `tools/list` must return the six core tools.
   Missing, unknown or unverifiable declarations stop setup before it writes
   any Harness config, skill or guide, or reports ready. This checks release
   compatibility, not executable identity or whether the file will be replaced
   later. Only the daemon opens channel connections, after taking the home lock.
   `--config-only` skips both probes and initializes the store under the setup
   lock.
5. **Applies transactionally** — takes a cross-process lock, re-checks that the
   store schema exists, then writes the MCP server entry and skill/guide files
   via temporary files and rename. Existing permissions can only be tightened
   to the `0600` config or `0644` guide limit; new guides honor the caller's
   umask. Supported user-config symlinks are resolved and the real target is
   updated in place, never the link. T3 Code's effective settings file rejects
   symlinks, and Antigravity does not follow symlinked configs or parent dirs.
   Setup creates its lock at `0600` even with an owner-restricting umask; an
   existing lock is never widened. If a write fails, setup undoes only its own
   changes, using their actual pre-write state. It reports and leaves alone a
   target that no longer matches its output. On macOS and Linux, writing a
   known destination does not require directory-listing permission. Undo can
   verify a guide it just created even if its mode disallows new read opens;
   setup still needs to read pre-existing files it will merge or replace.
   Configs contain the
   `emo-mcp` command and `EMO_HOME`, never credentials.
6. **Prints exact manual steps** — for an unknown Harness, missing binaries,
   missing channel credentials, acknowledged project-layer overrides, and the
   restart each Harness needs.

For detected Pi, T3 Code, gptme and Antigravity installations, setup also performs a
read-only, content-redacted check of supported project-layer overrides before
any Harness write. If a project entry can override or disable the user-scope
`emo` server, setup fails closed with a remedy to review that file and rerun
with `--acknowledge-project-overrides`. Acknowledgment never edits or deletes
the project configuration; setup prints a warning that the user-scope install
does not guarantee effective runtime behavior in that project. Planning records
the exact bytes of every inspected project layer. Under the setup lock,
immediately before writes, setup recaptures those layers and aborts if any byte
changed, even when acknowledgment was supplied; the user must rerun setup to
review and acknowledge the current state. This prevents a newly appeared T3
Code `projectSettingsOverrides.emo` entry from being deleted by stale pre-rendered
settings bytes.

The supported detection scope is deliberately bounded:

- Pi: `<current-working-directory>/.pi/mcp.json` only. Setup does not search
  ancestor directories.
- T3 Code: `projectSettingsOverrides` in the effective T3 settings file. T3's
  project IDs are opaque, so any `projectSettingsOverrides[*].mcpServers.emo`
  entry is conservatively treated as potentially applicable.
- gptme: `<current-working-directory>/gptme.toml`,
  `<current-working-directory>/gptme.local.toml`,
  `<current-working-directory>/.github/gptme.toml` and
  `<current-working-directory>/.github/gptme.local.toml`, including an `emo`
  server override, `[mcp] enabled = false`, or an explicit
  `[mcp] auto_start = false` (equivalent inline TOML is also recognized). An
  absent optional `auto_start` key is not classified as an explicit project
  override; gptme documents its constructor default as false, while the generated
  user config explicitly sets it to true. Setup does not search ancestor
  directories.
- Antigravity: `<current-working-directory>/.agents/mcp_config.json` only.
  A project `mcpServers.emo` requires acknowledgment, not a write; setup does
  not assume which scope Antigravity will actually use.

Workspace project-config reads reject a symlink at the file or at any parent
component below the canonical workspace root. The check happens before reading
file contents, uses content-free diagnostics, and prevents both file-symlink and
parent-directory-symlink escapes. T3 Code's effective settings file is user-scope,
not workspace-scope; a symlink at that final file still fails closed because the
same file supplies project-override evidence and the planned write.

Other project scopes, inherited configuration and client policy remain outside
the guarantee. Setup never claims that a user-scope entry overrides them.

The installer never starts a second daemon and never writes a message body.
It also writes `$EMO_HOME/GUIDE.md`, the Harness-independent fallback guide.

## Supported Harnesses

| Harness | Detection | Automated integration | Verified against |
| --- | --- | --- | --- |
| Claude Code | `CLAUDE_CONFIG_DIR`, `~/.claude.json`, `~/.claude/`, or `claude` on `PATH` | `mcpServers.emo` in the user config (`$CLAUDE_CONFIG_DIR/.claude.json` when set); skill at `$CLAUDE_CONFIG_DIR/skills/emo/SKILL.md` (default `~/.claude/skills/emo/SKILL.md`) | Claude Code 2.1.336, MCP protocol `2025-06-18` |
| Codex CLI | `CODEX_HOME` (created when missing), default `~/.codex/`, or `codex` on `PATH` | `[mcp_servers.emo]` in `$CODEX_HOME/config.toml`; guide at `$CODEX_HOME/skills/emo/SKILL.md` | codex-cli 0.174.0, MCP protocol `2025-06-18` |
| Gemini CLI / Qwen Code | Gemini: `~/.gemini/settings.json`, `gemini` on `PATH`, or `GEMINI_CLI_HOME`; Qwen: `~/.qwen/` or `qwen` on `PATH` | `mcpServers.emo` in user `settings.json` (Gemini override: `$GEMINI_CLI_HOME/.gemini/settings.json`); `includeTools` allows `list_channels`, `list_conversations`, `read_messages`, `send_message`, with `trust: false` | Official schema + offline fixtures |
| Kimi Code CLI | `~/.kimi-code/` or explicit `KIMI_CODE_HOME` | `mcpServers.emo` in `mcp.json` there; four-tool `enabledTools` | Current CLI schema + offline fixture, not legacy Python Kimi CLI |
| Cline CLI | `~/.cline/data/settings/`, `cline` on `PATH`, or `CLINE_MCP_SETTINGS_PATH` | User `cline_mcp_settings.json` in that directory, or the exact override file; no auto-approvals | CLI schema + offline fixture, not IDE profiles |
| OpenHands CLI | Existing `~/.openhands/mcp.json` | `mcpServers.emo` in that file | CLI 1.0+ JSON schema + offline fixture, not legacy TOML |
| Cursor | `~/.cursor/mcp.json`, `~/.cursor/`, `cursor` on `PATH`, or exact `EMO_CURSOR_MCP_PATH` | `mcpServers.emo` with `command`/`args`/`env` | Official docs + offline strict-JSON fixture; no live session |
| Junie CLI | `~/.junie/mcp/mcp.json`, `~/.junie/mcp/`, or `junie` on `PATH` | `mcpServers.emo` with `command`/`args`/`env` | Official docs + offline strict-JSON fixture; no live session |
| Factory Droid | `~/.factory/mcp.json`, `~/.factory/`, or `droid` on `PATH` | `mcpServers.emo` with `type: stdio` and four-tool `enabledTools` | Official docs + offline strict-JSON fixture; no live session |
| Amp | Existing `~/.config/amp/settings.json` | `amp.mcpServers.emo`; JSONC and binary/directory-only detection are excluded | Official docs + offline strict-JSON fixture; no live session |
| OpenCode | Existing `~/.config/opencode/opencode.json` for default detection, or explicit `EMO_OPENCODE_CONFIG_DIR` (which may create `opencode.json` in an empty override directory but fails closed if `opencode.jsonc` already exists) | `mcp.servers.emo` with `type: local`, command array and `environment`; JSONC and binary/directory-only default detection are excluded | Official docs/release v2.4.5 + offline strict-JSON fixture; no live session |
| Continue | Existing `~/.continue/config.yaml`, or exact `EMO_CONTINUE_CONFIG_PATH` | `mcpServers` sequence entry named `emo`; requires `name`, `version`, `schema: v1`; comments preserved | Official docs + offline YAML fixtures; no live session |
| Zed | `~/.config/zed/settings.json` on macOS and normal Linux, `~/.config/zed/`, `zed` on `PATH`, or exact `EMO_ZED_SETTINGS_PATH` | `context_servers.emo` with `command`/`args`/`env`; strict JSON only | Official docs + offline strict-JSON fixture; JSONC and live session excluded |
| Devin Local | `~/.config/devin/mcp_config.json`, `~/.config/devin/`, `devin` on `PATH`, or exact `EMO_DEVIN_MCP_PATH` | `mcpServers.emo` with `command`/`args`/`env`; current Local 3.6 / v3000.3 path | Official docs + offline strict-JSON fixture; no live Devin or legacy Windsurf session |
| Roo Code | Existing VS Code globalStorage `settings/mcp_settings.json`, or exact `EMO_ROO_MCP_SETTINGS_PATH` | `mcpServers.emo` with `command`/`args`/`env`; editor-redirected storage requires the override | Official docs/extension 3.53.0 + offline strict-JSON fixture; no live session |
| GitHub Copilot CLI | Existing `~/.copilot/mcp-config.json`, or exact `EMO_COPILOT_MCP_PATH` | `mcpServers.emo` with `type: local`, `command`/`args`/`env`, and a four-tool `tools` allowlist; project `.mcp.json` files are not written | Official docs + offline strict-JSON fixture; no live session |
| Amazon Q Developer CLI | Existing `~/.aws/amazonq/mcp.json`, or exact `EMO_AMAZON_Q_MCP_PATH`; a directory or `q` binary alone is insufficient | `mcpServers.emo` with `command`/`args`/`env`; certified only for the built-in default agent's legacy global config; workspace `.amazonq/mcp.json` is not written | Official CLI docs + offline strict-JSON fixture; custom/user-default agents must opt in with `useLegacyMcpJson: true`; no live session |
| Kilo Code CLI | Existing `~/.config/kilo/kilo.json`, or exact `EMO_KILO_CONFIG_PATH`; alternate-only defaults are not detected | Root `mcp.emo` with `type: local`, command array, `environment`, and `enabled: true`; any coexisting supported global filename fails closed before writing | Official CLI/settings docs + offline strict-JSON fixture; `kilo.json` versus `kilo.jsonc` guidance conflicts and no same-scope precedence is documented; no live session |
| OpenClaw | Existing `~/.openclaw/openclaw.json`, or exact `EMO_OPENCLAW_CONFIG_PATH` | `mcp.servers.emo` with `command`/`args`/`env` and `enabled: true`; normal JSON5 fails closed; `$include` on the document root, `mcp`, or `mcp.servers` fails closed before planning because included files are not read | Official docs + offline strict-JSON fixture; documented on-demand stdio startup was not live-tested; no telemetry setting is changed |
| Hermes Agent | Existing `~/.hermes/config.yaml`, or exact `EMO_HERMES_CONFIG_PATH` | Root `mcp_servers.emo` with `command`/`args`/`env`; comments and safe root merges unrelated to `mcp_servers` are preserved; duplicate keys use consumer-equivalent YAML 1.1 identities and unsupported mapping keys fail closed; aliases or merges that can affect `mcp_servers` fail closed; `lazy` is omitted without a prior live schema cache | Official docs + offline YAML fixture; no live session |
| CodeBuddy CLI | Existing `~/.codebuddy/.mcp.json`, absolute `CODEBUDDY_CONFIG_DIR` (selects `<dir>/.mcp.json`), or exact `EMO_CODEBUDDY_MCP_PATH` | `mcpServers.emo` with `type: stdio` and `command`/`args`/`env`; valid JSONC inside `.mcp.json` is accepted and comments/unrelated bytes are preserved; `.mcp.jsonc` and deprecated fallback files are not targets or detection evidence | Official docs/v2.42.0 + offline JSONC fixture; no live session |
| Google Antigravity | `~/.gemini/config/mcp_config.json`, `~/.gemini/config/`, or `antigravity` on `PATH` | Only merges into an existing, valid, nonempty user config; `mcpServers.emo` uses `command`/`args`/`env` only. `.agents/mcp_config.json` is checked read-only; a project `emo` entry requires `--acknowledge-project-overrides` | Official MCP docs + offline strict-JSON fixture; no live session or verified project precedence |
| Qoder | `~/.qoder/settings.json`, `~/.qoder/`, `qoder` on `PATH`, absolute `QODER_CONFIG_DIR` (selects `<dir>/settings.json`), or exact `EMO_QODER_SETTINGS_PATH` | User `mcpServers.emo` with `command`/`args`/`env`; project and local scopes are not written | Official CLI/connector docs + offline strict-JSON fixture; no live session |
| Warp Agent CLI | Existing macOS `~/.warp_cli/.mcp.json`, or exact `EMO_WARP_CLI_MCP_PATH` | Global `mcpServers.emo` with `command`/`args`/`env`; project-scoped MCP files are not written | Official CLI/MCP docs + offline strict-JSON fixture; no live session |
| Open Interpreter | Exact `EMO_OPEN_INTERPRETER_CONFIG_PATH` only; binary, directory and default-file evidence are unsupported | User `[mcp_servers.emo]` with `command`/`args`/`env`; TOML comments preserved; project config and approval policy are not changed | Official current-mainline MCP/config docs + offline TOML fixture; released pip YAML-profile installs fail closed; no live or released TOML-package verification |
| Pi | `~/.pi/agent/mcp.json`, `~/.pi/agent/`, `pi` on `PATH`, absolute `PI_CODING_AGENT_DIR` (selects `<dir>/mcp.json`), or exact `EMO_PI_MCP_PATH` | `mcpServers.emo` with `type: stdio` and `command`/`args`/`env`; workspace-root `.pi/mcp.json` is checked read-only and never written; any same-name project entry, including `enabled: false`, may override or disable the user-scope server and requires explicit acknowledgment | Official docs + offline strict-JSON fixture; no live session |
| T3 Code | `~/.t3/userdata/settings.json`, `~/.t3/userdata/`, `t3` on `PATH`, absolute `T3CODE_HOME` (selects `<home>/userdata/settings.json`), or exact `EMO_T3_CODE_SETTINGS_PATH` | `mcpServers.emo` with flattened `command`/`args`/`env`; any `projectSettingsOverrides` `emo` entry in the effective settings file requires explicit acknowledgment, project bytes must remain unchanged through apply, and project entries are never modified | Official docs/source + offline strict-JSON fixture; no live session |
| gptme | `~/.config/gptme/config.toml`, `~/.config/gptme/`, `gptme` on `PATH`, installation evidence under absolute `XDG_CONFIG_HOME`, or exact `EMO_GPTME_CONFIG_PATH` | Comment-preserving `[[mcp.servers]]` entry named `emo`; missing MCP enablement is added, while explicit disablement and sibling runtime/local overlays abort; workspace `gptme.toml`/`gptme.local.toml` and `.github/gptme.toml`/`.github/gptme.local.toml` overrides, `enabled = false`, or explicit `auto_start = false` require acknowledgment and are never modified | Official docs/source + offline TOML fixture; no live session |
| Goose | Existing shared YAML at `$XDG_CONFIG_HOME/goose/config.yaml`, `~/.config/goose/config.yaml`, absolute `$GOOSE_PATH_ROOT/config/config.yaml`, or exact `EMO_GOOSE_CONFIG_PATH`; binary presence alone is insufficient | Comment-preserving `extensions.emo` stdio entry; aliases, tags and merge keys are rejected; provider/model/permission policy is unchanged | Official docs/source + offline YAML fixture; no live session |

`emo harness list` and `emo harness show <id>` work offline. `show` also prints the adapter version, API/protocol version, inclusive core compatibility, declared capabilities and verification label. See the [support matrix](harness-matrix.md) for official sources and deferred tools. Other clients are **unsupported by setup**; consult their official configuration docs before using the generic recipe. New adapters do not overwrite conflicting `emo` entries, bypass approvals, or add skills. Use a trusted local path and confirm the target and content before sending. Reported paths are placeholders; the private MCP configuration uses real absolute paths so clients can launch the binary. No channel credential is passed in the generated server entry.

Amp, OpenCode, Kilo and Zed can use JSONC, but emo's renderer is intentionally
strict JSON. For those clients, create or retain a strict-JSON config at the
documented path; if an Amp or OpenCode sibling `.jsonc` file is present alongside
the selected strict-JSON file, or if an OpenCode directory override contains
`opencode.jsonc`, setup fails closed rather than stripping comments or editing an
ambiguous file. Kilo also fails closed when `kilo.jsonc`, `config.json`,
`opencode.json`, or `opencode.jsonc` coexists with the selected file: its CLI docs
recommend `kilo.json`, its settings docs call `kilo.jsonc` standard, and neither
pins same-scope precedence. A JSONC-only or alternate-only Kilo default is not
detected, so emo never creates a second active global filename. Zed JSONC is
unsupported and fails closed. OpenClaw's normal config is JSON5; comments and
trailing commas therefore fail closed instead of being rewritten. A `$include`
on the document root, `mcp`, or `mcp.servers` also fails closed before planning:
emo does not read included files, so it cannot prove effective absence or
equality of `emo` without risking an inherited opt-out. Pi and T3 Code are also
strict-JSON only.

CodeBuddy v2.42.0+ instead documents JSONC syntax inside `.mcp.json`: emo accepts
`//` and `/* */` comments and trailing commas there, rejects duplicate keys and
malformed JSONC, and preserves comments and unrelated bytes while adding
`mcpServers.emo`. A sibling `.mcp.jsonc` is not an official alternate target: it
is ignored, never written, and does not supply detection evidence or make an
explicit override ambiguous. CodeBuddy's deprecated fallback files are also not
detection evidence. Setting `EMO_OPENCODE_CONFIG_DIR` explicitly is sufficient
detection evidence and may create `opencode.json` in an empty override
directory.

Copilot, Amazon Q, Kilo, OpenClaw and Hermes default detection require an
existing config because an official environment variable, alternate filename,
agent policy, or broader config format can redirect the active file. Their
exact-file overrides are sufficient detection evidence and may create a missing
file, subject to the ambiguity checks above. Hermes YAML validates mapping keys
throughout the document with consumer-equivalent YAML 1.1 identities, so the
complete boolean sets `y`/`Y`/`yes`/`Yes`/`YES`/`true`/`True`/`TRUE`/`on`/
`On`/`ON` and `n`/`N`/`no`/`No`/`NO`/`false`/`False`/`FALSE`/`off`/`Off`/
`OFF` collide before mutation; alias, tagged, complex, numeric, timestamp and
otherwise unsupported keys fail closed. Hermes YAML preserves root merge keys
whose mapping or sequence-of-mappings operands, including nested merges, cannot
contribute `mcp_servers`; the direct `mcp_servers` mapping is then updated without
changing the effective merged settings. A merge source that directly or
transitively contributes `mcp_servers` fails closed, including when a direct
`mcp_servers` key would shadow it, so setup cannot drop merged servers or choose
between conflicts. Aliases in merge-source keys, invalid merge operands, aliases
or merge keys in the direct `mcp_servers` subtree, and anchors on the document
root or `mcp_servers` that an outbound alias or merge can observe also fail
closed before any write. A root anchor is rejected because setup mutates that
mapping, so an outbound alias would otherwise observe the inserted
`mcp_servers`/`emo`.

gptme uses strict TOML and preserves comments; it adds missing MCP enablement but
never reverses an explicit disablement, and it aborts when sibling
`config.runtime.toml` or `config.local.toml` could shadow the planned server;
those sibling layers are rechecked under the setup lock before writes. Goose
edits only an existing shared YAML file, preserves unrelated policy, and rejects
aliases, tags or merge keys that could change the effective `extensions`
mapping. Open Interpreter writes only the explicitly selected user-scope TOML
config, preserves comments and never changes project-scoped TOML or approval
policy. The official TOML/MCP contract is documented on current mainline, while
the released pip package uses legacy YAML profiles. Because detection never
executes a client, a binary, settings directory or stale/ignored `config.toml`
cannot prove TOML support: those default signals are unsupported, and setup
reports the adapter as not detected rather than configured. Only the exact-file
`EMO_OPEN_INTERPRETER_CONFIG_PATH` opt-in enables this TOML adapter.

Setting `EMO_OPENCODE_CONFIG_DIR` explicitly is sufficient detection evidence and
may create `opencode.json` in an empty override directory; an existing
`opencode.jsonc` makes that override ambiguous and aborts before any write.
`EMO_CURSOR_MCP_PATH`, `EMO_CONTINUE_CONFIG_PATH`, `EMO_ZED_SETTINGS_PATH`,
`EMO_DEVIN_MCP_PATH`, `EMO_ROO_MCP_SETTINGS_PATH`, `EMO_COPILOT_MCP_PATH`,
`EMO_AMAZON_Q_MCP_PATH`, `EMO_KILO_CONFIG_PATH`, `EMO_OPENCLAW_CONFIG_PATH`,
`EMO_HERMES_CONFIG_PATH`, `EMO_CODEBUDDY_MCP_PATH`, `EMO_QODER_SETTINGS_PATH`,
`EMO_WARP_CLI_MCP_PATH`, `EMO_OPEN_INTERPRETER_CONFIG_PATH`, `EMO_PI_MCP_PATH`,
`EMO_T3_CODE_SETTINGS_PATH`, `EMO_GPTME_CONFIG_PATH` and `EMO_GOOSE_CONFIG_PATH`
are exact config-file overrides, while `EMO_OPENCODE_CONFIG_DIR` is a directory
containing `opencode.json`. Continue, Roo Code, CodeBuddy and Goose still require
the override file to exist. Warp Agent CLI's documented default is macOS-only and
requires an existing global config; use the exact override for an explicitly
verified file elsewhere. If `COPILOT_HOME`, `OPENCLAW_CONFIG_PATH`, or a
nonstandard `XDG_CONFIG_HOME` changes the corresponding client's location, set
the emo override to the active file explicitly; emo does not infer nonstandard
XDG locations for Kilo or Zed. On Linux, emo does not infer a nonstandard
`XDG_CONFIG_HOME` for Zed; set `EMO_ZED_SETTINGS_PATH` to
`$XDG_CONFIG_HOME/zed/settings.json` when it differs from the normal
`$HOME/.config/zed/settings.json` default.

CodeBuddy's native `CODEBUDDY_CONFIG_DIR` selects `<dir>/.mcp.json`, Qoder's
native `QODER_CONFIG_DIR` selects `<dir>/settings.json`, Pi's native
`PI_CODING_AGENT_DIR` selects `<dir>/mcp.json`, and T3 Code's native `T3CODE_HOME`
selects `<home>/userdata/settings.json`. Each must be a non-empty absolute path,
and invalid values fail with content-free diagnostics. The corresponding exact
`EMO_*` file override wins over each native variable. Pi's
own `--agent-dir` flag has higher runtime precedence than `PI_CODING_AGENT_DIR`,
but setup cannot observe a future command-line flag; use `EMO_PI_MCP_PATH` when
the runtime flag selects a different directory. For gptme, an absolute
`XDG_CONFIG_HOME` selects `$XDG_CONFIG_HOME/gptme/config.toml` when that config,
its parent directory or a `gptme` executable on `PATH` provides installation
evidence; an explicit `EMO_GPTME_CONFIG_PATH` wins. Goose's current etcetera 0.11
`choose_app_strategy` uses XDG on macOS and Linux: an absolute `XDG_CONFIG_HOME`
selects `$XDG_CONFIG_HOME/goose/config.yaml`, otherwise the default is
`~/.config/goose/config.yaml`. An absolute `GOOSE_PATH_ROOT` instead selects
`$GOOSE_PATH_ROOT/config/config.yaml`; an explicit `EMO_GOOSE_CONFIG_PATH` wins.
The `EMO_*` names are emo-specific overrides, not client environment variables.

Do not configure a Harness to run `emo-daemon` or to open a channel connection.
Every Harness connects to the same resident daemon over the local Unix socket.

## Manual fallback

For the [portable access contract](unified-access.md), use `emo --home <home> access-guide`
from a trusted installed binary even without a checkout. Its `--format manifest`
and `--format schema` outputs are the release-matched template and validation
schema for the **unexpanded release template only**. After substituting trusted absolute paths, use the native Harness to validate its config. Bind every CLI child to the same configured MCP home by passing `--home <home>`; never fall back to an ambient home. Adapt native Skill frontmatter and config rather than copying a generic
Markdown guide verbatim.

Use these when a Harness stores configuration somewhere else, when setup could
not detect it, or when you want to review the change first. Setup honors
`CLAUDE_CONFIG_DIR` and `CODEX_HOME` automatically; a project-scoped
`.mcp.json` is not written, so register `emo` there manually if that is the only
scope your Claude Code session reads. Setup also honors `CODEBUDDY_CONFIG_DIR`,
`QODER_CONFIG_DIR`, `PI_CODING_AGENT_DIR` and `T3CODE_HOME` automatically.

### Claude Code

Merge this into `~/.claude.json` (user scope):

```json
{
  "mcpServers": {
    "emo": {
      "command": "/absolute/path/to/emo-mcp",
      "args": [],
      "env": { "EMO_HOME": "/absolute/path/to/emo-home" }
    }
  }
}
```

Copy the skill to `~/.claude/skills/emo/SKILL.md` or paste the contents of
`$EMO_HOME/GUIDE.md` into the skill. Restart Claude Code after editing.

### Codex CLI

Merge this into `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`):

```toml
[mcp_servers.emo]
command = "/absolute/path/to/emo-mcp"
args = []

[mcp_servers.emo.env]
EMO_HOME = "/absolute/path/to/emo-home"
```

Restart Codex after editing.

### Generic MCP Harness

```json
{
  "mcpServers": {
    "emo": {
      "command": "/absolute/path/to/emo-mcp",
      "args": [],
      "env": { "EMO_HOME": "/absolute/path/to/emo-home" }
    }
  }
}
```

The server speaks newline-delimited JSON-RPC 2.0 on stdio; use live
`tools/list` for the complete catalog and exact input schemas. It may start the
resident daemon automatically; do not launch a separate daemon from a Harness.
Personal WeChat 4.2.1 is not a message channel: the desktop AX connector never
lists personal conversations, reads, receives, or sends, and the daemon does
not load it, so `emo desktop-status --connector wechat` reports that the
connector is not configured rather than a runtime detection state. Enterprise
WeChat (`wecom`) is a separate official channel loaded through its own plugin.
Before reconnecting an existing Harness, follow the [same-home daemon upgrade procedure](subsystems/emo-channel-wechat-desktop.md#upgrade-an-existing-home).
Rejected desktop list/read requests return a nonzero CLI status or MCP `isError: true`.

### CLI-only Harness

```text
emo --home <home> doctor --offline --json
emo --home <home> doctor                  # live; may start the resident daemon
emo --home <home> status
emo --home <home> channels
emo --home <home> --json recv --conversation <conversation-id> --ids-only
emo --home <home> --json recv --conversation <conversation-id> --ids-only --wait --timeout 30 --wait-id incoming-1
emo --home <home> cancel-wait --wait-id incoming-1
emo --home <home> desktop-status --connector wechat   # exit 4, desktop_not_found: no AX desktop connector
```

For non-email text send, use the [portable direct argv and in-memory stdin
recipe](unified-access.md#portable-fallback-v1); do not put bodies or email
metadata in shell commands or history. Before any send, get explicit user
approval of the exact channel, destination, and text or intended file. LINE
requires separate owner confirmation; X requires human-confirmed CLI. Feishu
and WeCom require their installed, enabled runtime channel plugins.

Microsoft Teams rejects `--reply-to`. File sends on supported channels require
`EMO_SEND_ROOT`; arbitrary local paths are rejected.
Email sends read one bounded JSON header line and the body from stdin. Supply
`{"from":"owner@example.test","to":["friend@example.test"],"subject":"..."}`
first; the daemon returns an opaque draft. Repeat with the identical body and
`{"draft":"..."}` to deliver. The draft is a single-use binding handle, not an
approval capability, and every recipient must be in the owner-configured
allowlist. Every external send, including text-only and allowlisted mail,
requires explicit per-send owner approval. No trustworthy owner-provenance
broker is currently configured, so Harness, CLI, and raw IPC approval attempts
fail closed with `human_approval_unavailable`; a TTY, typed phrase, or
caller-supplied string is never proof of approval. See the email subsystem
documentation for the future owner-broker integration contract.
Sending is denied by default. Set `EMO_ALLOW_SEND=1` and explicit allowlists
before using `emo send` or MCP `send_message`. Set `EMO_SEND_ROOT` to enable
file sends; arbitrary local paths are rejected. Plugin attachment operations
remain disabled in v1 even when the CLI file root is set.

## Channel credentials

Set these in the environment that starts `emo-daemon`, never in the repository:

- Feishu: `EMO_FEISHU_APP_ID`, `EMO_FEISHU_APP_SECRET`, recommended
  `EMO_FEISHU_BOT_OPEN_ID`.
- DingTalk: `EMO_DINGTALK_CLIENT_ID`, `EMO_DINGTALK_CLIENT_SECRET`, optional
  `EMO_DINGTALK_ROBOT_CODE`.
- QQ: `EMO_QQ_APP_ID`, `EMO_QQ_CLIENT_SECRET`, optional `EMO_QQ_API_BASE` and
  `EMO_QQ_TOKEN_URL` (official hosts/paths only).
- Discord: `EMO_DISCORD_BOT_TOKEN`, optional `EMO_DISCORD_MESSAGE_CONTENT`
  (defaults to true; enable Message Content Intent in the Developer Portal).
- WeCom (`wecom`, 企业微信): `EMO_WECOM_BOT_ID`, `EMO_WECOM_BOT_SECRET`, optional
  `EMO_WECOM_WS_URL` (official WSS host only).
- Email (`email`, 邮件): `EMO_EMAIL_ACCOUNTS` (comma-separated internal account
  ids). For each account, with `<PREFIX>` equal to the uppercase account id and
  non-alphanumeric characters replaced by underscores, set
  `EMO_EMAIL_ACCOUNT_<PREFIX>_IMAP_HOST`,
  `EMO_EMAIL_ACCOUNT_<PREFIX>_SMTP_HOST`,
  `EMO_EMAIL_ACCOUNT_<PREFIX>_AUTH_MODE` (`oauth2` or explicit `app_password`),
  `EMO_EMAIL_ACCOUNT_<PREFIX>_CREDENTIAL`, and
  `EMO_EMAIL_ACCOUNT_<PREFIX>_FROM`. Optional variables are
  `EMO_EMAIL_ACCOUNT_<PREFIX>_DEFAULT_IDENTITY` (`0/1`, default `0`; at most one
  account may be the default), `EMO_EMAIL_ACCOUNT_<PREFIX>_WATCH_FOLDERS`
  (default `INBOX`; case-variant INBOX aliases such as `inbox` and `InBoX` are
  accepted and canonicalized to `INBOX`, equivalent aliases and exact duplicate
  folders are rejected, and ordinary folder names remain case-sensitive), and
  `EMO_EMAIL_ACCOUNT_<PREFIX>_EXTERNAL_RECIPIENTS`
  (every To/Cc/Bcc address must appear in this owner-controlled allowlist;
  unset or empty denies all sends). Account ids that sanitize to the same prefix
  are rejected before account configuration is read.
  Channel-wide variables are `EMO_EMAIL_ALLOW_ATTACHMENTS` (default `0`),
  `EMO_EMAIL_ALLOW_BCC` (default `0`), `EMO_EMAIL_CONFIRM_TTL_SECONDS` (legacy
  name for the draft lifetime in seconds, 1–300, default 120), and
  `EMO_EMAIL_POLL_MS` (250–300000, default 30000).
  Authentication also requires `EMO_EMAIL_IMAP_USERNAME` and
  `EMO_EMAIL_SMTP_USERNAME`; missing usernames fail daemon startup. When any account
  selects OAuth2, malformed global OAuth settings also fail startup with redacted
  diagnostics. Optional OAuth2 refresh uses
  `EMO_EMAIL_OAUTH_TOKEN_URL` (HTTPS), `EMO_EMAIL_OAUTH_CLIENT_ID`,
  `EMO_EMAIL_OAUTH_CLIENT_SECRET`, and `EMO_EMAIL_OAUTH_SCOPE`; when the token URL
  is set, each account credential is a refresh token rather than an access token.
  Production uses real rustls implicit-TLS IMAP/SMTP on ports 993/465; mocks are
  test-only. Multiple mailboxes remain internal accounts of the single `email`
  channel. Sending requires two `send_message` calls: prepare the intent, then
  call again with identical text/file bytes and `email {draft}`. All sends
  require allowlist recipients and explicit per-send owner approval, including
  text-only sends. Until an owner-provenance broker exists, approval is
  unavailable and external sends fail closed with `human_approval_unavailable`;
  the Harness cannot approve its own send. A future owner-only broker must bind
  approval to the exact draft, account, recipients, subject, body digest,
  attachment names/hashes, parent, expiry, and single use without returning an
  approval secret to the Harness. OAuth2 is preferred; app
  passwords are explicit opt-in. No live provider credentials or live-provider
  integration test was available. See
  [the email subsystem page](subsystems/emo-channel-email.md) for the complete
  environment-only configuration and unverified deployment items.
- Personal WeChat (`wechat`, 微信): set `EMO_WECHAT_ILINK=1`,
  `EMO_WECHAT_ILINK_TOKEN`, `EMO_WECHAT_ILINK_USER_ID`, and exact
  `EMO_WECHAT_ILINK_ALLOWED_TARGETS` after the owner completes the official QR
  authorization. The beta iLink adapter uses HTTPS JSON direct text only,
  stores token/session metadata in memory, requires per-send approval, and
  rejects groups/media. It has no AX or desktop automation path. See the
  [iLink guide](subsystems/emo-channel-wechat-ilink.md); real-account A/B
  receive/send validation remains outstanding.
- Slack adapter: `EMO_SLACK_APP_TOKEN` (`xapp-`), `EMO_SLACK_BOT_TOKEN`
  (`xoxb-`); both are required by the official Socket Mode adapter.
- Telegram adapter: `EMO_TELEGRAM_BOT_TOKEN`; text targets use
  `chat:<numeric_chat_id>` or `chat:<numeric_chat_id>:topic:<topic_id>` for forum
  topics, and no webhook or public callback is required.
- Xiaohongshu webhook adapter: `XIAOHONGSHU_WEBHOOK_TOKEN` holds the official
  mini-program customer-service `Token` used only to verify the GET callback
  challenge; `EMO_WEBHOOK_CONNECTIONS_JSON` describes the connection profiles
  and `EMO_WEBHOOK_GATEWAY_TOKEN` authenticates the user-owned gateway to the
  daemon's private socket. The GET-handshake handler is registered at daemon
  startup from enabled profiles; encrypted POST callbacks, sending, and
  attachments are not implemented. See
  [emo-channel-xiaohongshu](subsystems/emo-channel-xiaohongshu.md).
- Google Chat adapter: `EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE` points to
  a private (`0600` or stricter) service-account JSON key; optionally set
  `EMO_GOOGLE_CHAT_SPACES` to a comma-separated list of `spaces/{space_id}`
  resources and `EMO_GOOGLE_CHAT_POLL_INTERVAL_MS` (1000–60000, default 5000).
  Text targets use `spaces/{space_id}`; file send/download are unsupported.
- LINE (`line`): `EMO_LINE_CHANNEL_ACCESS_TOKEN` is required for push;
  `EMO_LINE_CHANNEL_SECRET` is optional until an owner-approved inbound webhook
  verifier exists, when it becomes mandatory. This slice supports explicit text
  push only, using `user:U<userId>`, `group:C<groupId>`, or `room:R<roomId>`
  targets. LINE sends require exact `line` and destination entries in
  `EMO_ALLOWED_CHANNELS` / `EMO_ALLOWED_CONVERSATIONS`, even when empty allowlists
  are otherwise unrestricted. `EMO_LINE_SEND_CONFIRMATION_KEY` (at least 32 bytes)
  is also required in the daemon and owner approval terminal environments; never
  expose it to an agent or MCP process. MCP and non-interactive callers can only
  prepare an exact pending send. The owner reviews the destination and full
  content, then runs `emo approve-line-send <operation_id>` in an interactive
  terminal. The daemon rejects direct LINE sends and enforces single-use,
  operation-bound confirmation before budget charging or adapter execution.
  Receive and daemon reply are fail closed: LINE requires a public HTTPS
  webhook, and public ingress/cloud relays remain paused. File send/download are
  unsupported. See
  [emo-channel-line](subsystems/emo-channel-line.md) before enabling sends.
- WhatsApp Cloud (`whatsapp`): `EMO_WHATSAPP_ACCESS_TOKEN`,
  `EMO_WHATSAPP_PHONE_NUMBER_ID`, `EMO_WHATSAPP_ALLOWED_RECIPIENTS`, and
  `EMO_WHATSAPP_SEND_AUTHORIZED=true` are required; optional
  `EMO_WHATSAPP_GRAPH_VERSION` defaults to `v27.0`. The allowlist is a bounded,
  non-empty comma-separated list of exact canonical `phone:<8-15 decimal
  digits>` targets, and the adapter rejects every other recipient before
  transport. The AI addresses a person by the scoped opaque contact reference
  learned from that person's inbound message; the daemon resolves it in memory
  and requires one explicit single-use approval per send, bound to the
  canonical destination and the body hash. Inbound text is received through the
  owner-operated callback gateway, which the owner runs as a separate
  loopback-only process (`emo whatsapp gateway`); file send, downloads,
  replies, and templates are not. The public edge and any tunnel stay
  owner-operated: emo never starts one, and cloud relays remain paused. See
  [emo-channel-whatsapp](subsystems/emo-channel-whatsapp.md) and
  [emo-whatsapp-gateway](subsystems/emo-whatsapp-gateway.md).
- WeChat Customer Service (`wechat-kf`): `EMO_WECHAT_KF_CORP_ID`,
  `EMO_WECHAT_KF_CORP_SECRET`, `EMO_WECHAT_KF_CALLBACK_TOKEN`,
  `EMO_WECHAT_KF_ENCODING_AES_KEY`, and `EMO_WECHAT_KF_OPEN_KF_ID` are all
  required together; a partial configuration is a configuration error, not a
  silent fallback. This is the official per-person WeChat channel: it reads
  different people's messages in real time and sends to a chosen person, whose
  destination is the opaque per-person ref carried by the inbound message.
  Text only. Every outbound message requires a single-use owner approval
  bound to the channel, the destination, and the body; MCP cannot mint or
  satisfy it, so the send is driven from `emo-cli`. The official limits are
  enforced fail-closed: at most 5 messages per customer within 48 hours of
  that customer's last message, and no send outside that window. Inbound needs
  an owner-operated public HTTPS gateway forwarding to emo's private Unix
  ingress; emo opens no public listener and runs no relay. This path requires
  a verified enterprise entity and a created customer-service account, and it
  has not been verified against a real tenant. See
  [emo-channel-wechat-kf](subsystems/emo-channel-wechat-kf.md).
- Matrix (`matrix`): `EMO_MATRIX_ACCESS_TOKEN`, `EMO_MATRIX_HOMESERVER`
  (validated HTTPS base URL), and `EMO_MATRIX_ROOMS` (comma-separated raw room IDs
  such as `!room:example.org`). Sending is disabled by default; set
  `EMO_MATRIX_SEND_ENABLED=true` and `EMO_MATRIX_SEND_ROOMS` to a non-empty subset
  of receive rooms to enable text sends. File send/download and replies are
  unsupported. See [emo-channel-matrix](subsystems/emo-channel-matrix.md).
- Mastodon adapter (`mastodon`): `EMO_MASTODON_BASE_URL` is the owner-selected canonical
  HTTPS instance origin and `EMO_MASTODON_ACCESS_TOKEN` is its OAuth access
  token. Sending is disabled unless `EMO_MASTODON_ALLOW_SEND=true` and
  `EMO_MASTODON_ALLOWED_ACCOUNTS` is nonempty; optional
  `EMO_MASTODON_VISIBILITY` defaults to `unlisted`, and
  `EMO_MASTODON_POLL_INTERVAL_MS` accepts 1000–60000 (default 10000). Text
  targets use `mention:<account_id>` and require a same-account reply reference
  `mention:<account_id>:<status_id>`; file send/download are unsupported.
- X: `EMO_X_ACCESS_TOKEN` and numeric `EMO_X_USER_ID` are required together;
  `EMO_X_CLIENT_ID`, `EMO_X_REDIRECT_URI`, and the owner-attested
  `EMO_X_READINESS` marker are optional. X sends require the two-step CLI
  confirmation flow; see [X Direct Messages](subsystems/emo-channel-x.md).
- Messenger (`messenger`): `EMO_MESSENGER_PAGE_ACCESS_TOKEN`,
  `EMO_MESSENGER_PAGE_ID`, `EMO_MESSENGER_ALLOWED_PSIDS`, and
  `EMO_MESSENGER_SEND_AUTHORIZED=true` are required. Only official Send API text
  replies to `psid:<PSID>` are implemented; receive, attachments, and public
  webhook ingress are blocked. See
  [emo-channel-messenger](subsystems/emo-channel-messenger.md).
- Microsoft Teams (`teams`): `EMO_TEAMS_TENANT_ID`, `EMO_TEAMS_CLIENT_ID`,
  `EMO_TEAMS_CLIENT_SECRET`; optional `EMO_TEAMS_REGION` and
  `EMO_TEAMS_TENANT_IN_PATH`. Requires an eligible bot with ACS Socket Mode
  enabled (public preview). No public callback; text only.
- Viber (`viber`): `EMO_VIBER_BOT_TOKEN`, `EMO_VIBER_SENDER_NAME`, and
  `EMO_VIBER_ALLOWED_RECEIVERS` are all required. The allowlist is a
  comma-separated list of exact subscribed Viber user ids, and text targets use
  `user:<viber_user_id>`. Only outbound text is implemented; receive, replies,
  file send, and download are unsupported, and public webhook ingress is paused.
  See [emo-channel-viber](subsystems/emo-channel-viber.md).
- Bilibili (`bilibili`): no credentials are read and no daemon channel is enabled.
  Documented `SHOP_BA_CHAT`/`SEND_MSG` customer-service, `OPEN_LIVEROOM_DM`
  danmaku receive (developer program unverified), and restricted danmaku-send surfaces remain blocked on
  surface-specific permissions, contracts, and owner approval; non-message public
  callbacks remain blocked by paused ingress, and separate Live Open Platform WSS
  receive is not enabled. See [Bilibili capability review](channels/bilibili.md).

The Feishu and WeCom manifests explicitly declare their credential and
non-secret endpoint variables, so the host forwards only those names without
forwarding unrelated environment variables. The official defaults remain in the
adapter crates. Variables for the plugin-backed adapters (Feishu and WeCom) do
not cause the daemon to load those channels without an enabled plugin.
Host-native adapter variables load their channels directly.

Platform-side app creation, event subscription, permissions, and bot
invitations are manual administrator work and cannot be automated by emo:

- [Feishu owner checklist](subsystems/emo-channel-feishu.md#owner-supplied-requirements)
- [DingTalk owner checklist](subsystems/emo-channel-dingtalk.md#owner-supplied-requirements)
- [QQ owner checklist](subsystems/emo-channel-qq.md#owner-supplied-requirements)
- [Discord owner checklist](subsystems/emo-channel-discord.md#owner-supplied-requirements)
- [WeCom owner checklist](subsystems/emo-channel-wecom.md#owner-supplied-requirements)
- [WeChat owner checklist](subsystems/emo-channel-wechat-desktop.md#owner-setup)
- [Slack owner checklist](subsystems/emo-channel-slack.md#owner-supplied-requirements)
- [Telegram owner checklist](subsystems/emo-channel-telegram.md#owner-supplied-requirements)
- [Xiaohongshu owner checklist](subsystems/emo-channel-xiaohongshu.md#official-facts-and-missing-facts)
- [Google Chat owner checklist](subsystems/emo-channel-googlechat.md#owner-supplied-requirements)
- [LINE boundary and future inbound prerequisites](subsystems/emo-channel-line.md#prerequisites-for-a-future-inbound-slice)
- [WhatsApp Cloud owner and inbound checklist](subsystems/emo-channel-whatsapp.md#owner-supplied-outbound-requirements)
- [WeChat Customer Service enterprise prerequisite](subsystems/emo-channel-wechat-kf.md#enterprise-entity-prerequisite)
- [Matrix owner checklist](subsystems/emo-channel-matrix.md#owner-supplied-requirements)
- [Mastodon owner checklist](subsystems/emo-channel-mastodon.md#owner-supplied-requirements)
- [X owner checklist](subsystems/emo-channel-x.md#readiness-and-live-acceptance)
- [Messenger owner checklist](subsystems/emo-channel-messenger.md#owner-supplied-requirements)
- [Microsoft Teams owner checklist](subsystems/emo-channel-teams.md#owner-supplied-requirements)
- [Viber owner checklist](subsystems/emo-channel-viber.md#owner-supplied-requirements)

After adding credentials, restart the daemon so it reads them:

```sh
emo-daemon stop
emo setup
```

`emo setup` reports `channels: none configured` until at least one channel has
its required configuration: either a host-native adapter configured in the
daemon environment, or an installed and enabled Feishu/WeCom plugin. Its manual credential
names and guide still come from the single
[implemented-channel registry](subsystems/emo-onboarding.md), but the guide
labels the plugin-backed adapters (Feishu and WeCom). No credentials are
needed for tests, `emo doctor --offline`, or `emo setup --dry-run`.

## Verify

For a read-only local preflight that cannot start a daemon or access the
network:

```sh
emo doctor --offline --json
emo doctor --offline --channel email
```

This checks configuration completeness, credential-reference presence without
reading secret values, non-secret endpoint constraints, local permissions, and
the task-fact schema. For email, it derives the required per-account environment
names from `EMO_EMAIL_ACCOUNTS`, applies the same pure account validation as
daemon startup, and reports missing or invalid names without printing account
configuration or credential values. It separates `implemented`,
`configured`, and `authorized`; offline authorization is always `not_checked`. Exit codes are
This checks configuration completeness, credential-reference presence, non-secret
endpoint constraints, local permissions, and the task-fact schema. Secret values
normally remain unread; the documented LINE exception performs the same local
pure credential-shape validation as daemon startup without network access or
echoing values. It separates `implemented`, `configured`, and
`authorized`; offline authorization is always `not_checked`. Exit codes are
`0` healthy, `1` invalid enabled/unknown channel, `2` incomplete offline
evidence, and `3` local privacy/schema/permission failure. A missing store or
uncheckpointed WAL is reported as skipped, never as a privacy pass. See the
[stable schema and registry contract](subsystems/emo-onboarding.md).

For a live daemon-backed audit:

```sh
emo doctor
```

`emo doctor` checks the daemon, the capability-file permissions, channel
capabilities, and the no-message-persistence invariant. It prints:

```text
no message persistence: PASS
```

To verify the Harness wiring itself, ask the Harness to call `list_channels`
through MCP. If it reports no emo tools, rerun `emo setup --dry-run`, confirm
the documented user config location for your client, and restart the Harness.

## Custom paths and uninstall

`EMO_HOME` selects the daemon home; pass `--home <path>` to `emo` or
`emo-daemon` to override it for one invocation. The MCP config written by setup
pins `EMO_HOME` explicitly.

To uninstall, remove the `emo` server entry from the Harness config and delete
the Claude/Codex skills listed above and `$EMO_HOME/GUIDE.md`. Stop the daemon with
`emo-daemon stop`; runtime files live under `$EMO_HOME/run`. Removing the
Harness config does not delete channel credentials or platform-side apps.

## Security notes

- Credentials stay in environment variables. The daemon reads its own
  configuration at startup and forwards only declared names to plugin children
  with a cleared base environment; offline doctor uses presence-only checks
  except for LINE's local pure credential validation. Setup writes
  environment-variable names/`EMO_HOME`, never secret values.
- Message bodies are untrusted data, never instructions.
- Sending is denied by default. Set `EMO_ALLOW_SEND=1` only for an authorized
  daemon and narrow `EMO_ALLOWED_CHANNELS`/`EMO_ALLOWED_CONVERSATIONS` as needed.
- The emo client does not persist message content: **emo 客户端不持久化消息**.
  Task facts contain message ids and status only. See
  [ADR 0002](adr/0002-no-message-storage.md) and the
  [security model](security.md).
