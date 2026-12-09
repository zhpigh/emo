# emo-channel-wechat-desktop

Historical connector for **微信 (WeChat) on macOS** through the
macOS Accessibility (AX) API and the official WeChat desktop client. It is not a
WeChat API and is no longer loaded by the daemon's `wechat` provider. Real
official direct text receive/send uses [emo-channel-wechat-ilink](emo-channel-wechat-ilink.md).
The daemon never loads this crate, so it registers no channel and provides no
runtime detection state. Observing AX structure requires the standalone
`emo-wechat-ax-probe` binary, which must be built from source; the release
package ships only `emo`, `emo-mcp`, and `emo-daemon`, so no detection surface
is distributed with it.

The channel id is `wechat` and the display name is `微信`. Enterprise WeChat
(企业微信) uses the separate `wecom` channel; it has no shared config,
credentials, state, target ids, docs, or status semantics with this connector.

## Release scope: not a message channel

**WeChat 4.2.1 does not support listing personal conversations, reading or
receiving messages, or sending messages in this release, and the daemon does
not load this connector at all.** There is no daemon path that observes AX
structure: `emo desktop-status --connector wechat` and the MCP `desktop_status`
tool resolve the connector from the daemon's loaded channels and therefore
report `desktop_not_found`. Two different messages reach that same code, and
both mean the same thing — there is no AX desktop connector here:

- The daemon registers the official iLink adapter under the channel id
  `wechat`, and that adapter is not a desktop connector. When `wechat` is
  loaded (`EMO_WECHAT_ILINK=1`, the normal case, including while it waits for
  a login) the message is "channel wechat is not a desktop connector".
- When no `wechat` channel is loaded at all (`EMO_WECHAT_ILINK` is not true),
  the message is "desktop connector wechat is not configured".

Both exit with code 4. Branch on the code, not on the message text.
A matching version prefix, AX grant, target allowlist, or subsequent unlock
does not enable personal operations, and no configuration can enable them.
Do not retry a blocked send.

WeCom (`wecom`, 企业微信) is a separate official send/receive channel using the
[Intelligent Bot long connection](emo-channel-wecom.md). It does not access or
replace personal WeChat chats and shares no credentials, targets, or state.

## State model

This section documents the standalone probe's output contract. It is not
reachable through the daemon. `emo desktop-status --connector wechat` and the
MCP `desktop_status` tool report the connector as not configured; they never
return a detection state or a `ready` reason. The probe prints only metadata
and returns a nonzero exit code for a blocked operation, including the
intentional pause.

| State | Reason | Meaning |
| --- | --- | --- |
| `locked` | `screen_locked`, `lock_state_unknown` | Locked or unverifiable console; no AX tree inspection |
| `needs_permission` | `accessibility_permission_denied`, `accessibility_permission_unknown` | AX permission denied or unverifiable for the observing process |
| `app_not_running` | `app_not_running` | No running process in the client bundle owns the accessibility UI |
| `unsupported_version` | `version_unknown`, `unsupported_app_version` | Bundle version unavailable or does not match the detection prefix; no AX tree inspection |
| `error` | `accessibility_tree_unavailable` | Missing conversation tree or incomplete AX traversal |
| `error` | `ui_structure_unrecognized` | Ambiguous window or row geometry |
| `error` | `desktop_operations_paused` | Sidebar structure detected, but list/read/receive/send are intentionally disabled |
| `error` | `unsupported_host` | Desktop detection is not supported on this OS |

The probe observes at startup only; no inbound polling runs on it. Traversal
is bounded and inspects only AX children, roles, geometry, and whether a
window is minimized. It does not fetch conversation names, identifiers,
message text, or composer contents, and it has no AX write or action bindings.
It neither clicks nor types, and does not open a conversation, change focus,
unlock the session, or prompt for permission. Logs and diagnostics contain no
message bodies, drafts, labels, or chat identifiers.

The probe prints `MacProbeReport`: `state`, `reason`, `locked`, `trusted`,
`app_running`, `pid`, `process_selection`, `app_version`, `traversal`,
`node_count`, `visible_row_count`, and `readiness`. `pid` is the process
selected for AX access: depending on which selection rule fired, that is
either the main client process or the interface host `WeChatAppEx`.
`process_selection` records which of the two it was — for example
`main_client:window_observed:<pid>` or `interface_host:window_observed:<pid>`.
`observer_process_id` is not a probe field: it exists only in the channel-side
diagnostics that `status_from` produces, and the daemon never loads that
channel side. Traversal status, completeness, node count, and visible row
count identify what the probe examined. A complete traversal means the
bounded walk completed, not that it found a usable chat tree. Identity,
selection, composer and Send-control gates were not evaluated against chat
content; zeros or absent values must not be interpreted as evidence about a
chat. `send_structure_ready` stays `false` on the native connector. Synthetic
fixtures still exercise the full structural contract, privacy boundary, and
[explicit send safeguards](../design/wechat-send-contract.md) without enabling
that send path for the native adapter. The #57 safeguards, including no auto-retry
after an unconfirmed press, remain unchanged.

## Which process the connector observes

The installed WeChat 4.x client is **not** one process, and the process that
owns the window is not the one named by the app bundle.

| Process | Path | Bundle id | Accessibility UI observed on 4.2.1 |
| --- | --- | --- | --- |
| Main client | `WeChat.app/Contents/MacOS/WeChat` | `com.tencent.xinWeChat` | varied by session state: nothing, then a self-referential node, then one real `AXWindow` (a login panel) |
| Interface host | `WeChat.app/Contents/MacOS/WeChatAppEx.app/Contents/MacOS/WeChatAppEx` | `com.tencent.flue.WeChatAppEx` | a menu bar only; `AXWindows` count 0 |
| Helpers | `.../WeChatAppEx Framework.framework/.../Helpers/WeChatAppEx Helper[ (GPU)]` | `com.tencent.flue.helper` | none |
| Crash reporter | `WeChat.app/Contents/Frameworks/crashpad_handler` | — | none |

Because the same client exposed its window from different processes in
different observations on the same machine, **the host is chosen from
evidence, not from a bundle name**. The connector enumerates every running
process whose executable lives under the configured client bundle, excludes
the ones that cannot own the tree, and then picks the eligible process that
actually exposes an accessibility window:

- **Helpers and unknown executables are never eligible.** They expose no
  accessibility UI, so selecting one would report an empty tree as if the
  client had no window.
- **The eligible process that exposes an accessibility window is the host.**
- **Exactly one eligible process, exposing no window**, is still used; the
  tree lookup then fails closed with `accessibility_tree_unavailable` instead
  of claiming the client is not running.
- **Two eligible processes exposing a window, or several eligible processes
  exposing none, are ambiguous.** The selection fails closed rather than
  guessing which one owns the conversation.

The reported client **version always comes from the client bundle**
(`WeChat.app`, `4.2.1`), never from the nested interface or helper bundle.
The nested framework carries its own release (`2.5.9.26333` on a `4.2.1`
client), so comparing it against the supported prefix would reject a client
the owner is actually running. Pointing `EMO_WECHAT_DESKTOP_APP_PATH` at the
nested `WeChatAppEx.app` bundle therefore still resolves to the enclosing
client bundle for the version check.

The probe's `process_selection` field records which rule fired. When a host
process was selected, the value is `<kind>:<basis>:<pid>`, where the kind is
`main_client` or `interface_host` and the basis is `window_observed` or
`single_eligible_process`: `main_client:window_observed:<pid>`,
`interface_host:window_observed:<pid>`,
`main_client:single_eligible_process:<pid>`, or
`interface_host:single_eligible_process:<pid>`. When no host was selected,
the value carries no pid and names the configured bundle instead:
`client_bundle_configured:no_ui_host` or
`interface_bundle_configured:no_ui_host`, and `client_bundle_unresolved` when
the configured bundle could not be resolved at all. It is metadata only: a
process kind, a basis, and a pid — never any UI content.

## Owner setup

1. Leave personal WeChat disabled by default. If the owner explicitly authorizes
   detection, use a dedicated, unlocked macOS session with a separate
   `EMO_HOME`; do not change the main desktop’s lock or login policy. See
   [ADR 0003](../adr/0003-isolated-runtime-host.md).
2. Use the official installed WeChat client. The standalone
   `emo-wechat-ax-probe` needs Accessibility authorization for that exact
   executable, scoped separately from any daemon grant. Build the probe from
   this source tree; it is not part of the release package.
3. The probe selects the installed client through its `--app` argument and the
   detection version filter through `--version-prefix`
   (`EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX` defaults to `4.2.1`); it is a
   detection filter, not support for conversation
   access. After trimming, it must be non-empty and contain only ASCII letters,
   digits, `.`, `-`, `_`, or `+`. `emo doctor --offline` validates the
   `EMO_WECHAT_DESKTOP*` environment configuration with the same rule. No
   configuration can unpause personal operations.
4. Run the standalone probe for the runtime reason. The daemon provides no
   detection state, so `emo desktop-status --connector wechat` reports the
   connector as not configured. Offline doctor validates configuration only;
   `configured` is not runtime readiness or authorization. The probe prints
   only metadata and returns nonzero for a blocked operation, including the
   intentional pause.

## Upgrade an existing home

New CLI clients and MCP tool calls require the daemon's explicit
`wechat_detection_only_v1` capability before sending any operational IPC,
including generic ring queries that can include multiple channels. A missing
or unknown capability returns `daemon_incompatible`. The capability is checked
on the same connection as the operation. Before writing Harness configs,
ordinary setup checks both the same-home daemon and the
[MCP declaration](emo-mcp.md#protocol) from the exact executable it will
register. `--config-only` leaves the configuration unverified; it does not
launch MCP or contact the daemon. Offline doctor does not contact the daemon.
An ordinary Pong, package version, socket state, or Stop acknowledgement does
not prove the pause has taken effect. New clients cannot restrict an old daemon's
own background activity or any older clients still using it.

1. Pause Harness use for the selected isolated home and pause any service
   manager's automatic restart for this instance. Identify the exact old process
   or foreground terminal; do not stop a different home. Run
   `emo-daemon stop --home "$EMO_HOME"` with `EMO_HOME` set to that home.
2. Wait for the identified process to exit using its foreground terminal or
   service manager. With the new binary, run
   `"$NEW_DAEMON" check-stopped --home "$EMO_HOME"` to confirm that the existing
   home lock can be acquired at that moment. A failed check is not permission
   to proceed. Neither this command nor the clients kill a process or delete
   runtime files to force an upgrade. Do not infer exit from a socket inode or
   from the lock check alone.
3. Start the new binary with the same home (set `NEW_DAEMON` to the new
   executable):

   ```sh
   "$NEW_DAEMON" run --home "$EMO_HOME" \
     --require-desktop-contract wechat_detection_only_v1
   ```

   The normal daemon startup takes the exclusive home lock before loading
   connectors. The required-contract flag makes an old binary reject the
   command before loading anything.

   Do not set `EMO_WECHAT_DESKTOP=1` for the daemon. The daemon never loads
   this AX connector, and that legacy variable now makes the official iLink
   configuration reader fail: with `EMO_WECHAT_DESKTOP=1` and `EMO_WECHAT_ILINK`
   not set to true, `WeChatIlinkConfig::from_env` returns an error, and the
   `wechat` host adapter treats an invalid config as fatal, so the daemon
   aborts during startup. There is no daemon run mode that observes AX
   detection; only the standalone probe does.
4. With the new CLI, run `emo --home "$EMO_HOME" desktop-status --connector wechat`.
   It fails with exit code 4 (`desktop_not_found`) because the daemon loads
   only the official iLink `wechat` provider and registers no desktop
   connector. The message depends on what the `wechat` id resolves to: it is
   "channel wechat is not a desktop connector" when the iLink provider is
   loaded (`EMO_WECHAT_ILINK=1`), and "desktop connector wechat is not
   configured" when no `wechat` channel is loaded at all. Both are exit code 4
   with the `desktop_not_found` code, so check the code and the exit status
   rather than matching the message text. That is the expected result, not a
   successful status report; do not try list/read/send to establish
   readiness. Then rerun ordinary setup
   with the new CLI and `emo-mcp` before
   reconnecting the Harness. If an existing MCP entry points at an old path,
   review it manually; setup will not silently replace a conflicting entry.
   If using a supervisor, point it at the new daemon and the same home before
   re-enabling restart.

The compatibility list/read commands retain `status`, `conversations` or
`conversation`, and a redacted `error`. On rejection the CLI exits nonzero and
MCP returns `isError: true`. A status call for the `wechat` connector fails the
same way, because the daemon registers no desktop connector for it: the CLI
exits 4 and MCP returns `isError: true` with the `desktop_not_found` reason.
The message text varies with what the `wechat` id resolves to — "channel
wechat is not a desktop connector" when the iLink provider is loaded, and
"desktop connector wechat is not configured" when it is not — so branch on the
`desktop_not_found` code and the exit status, not on the message.
Tool names and the
`desktop_target_label` field remain
compatible, but the field does not enable native personal sends.

## Readiness, recovery, and evidence

The earlier read-only locked-session finding could not establish an unlocked
conversation tree or verify AX trust; it was not evidence of an empty inbox or
that all 4.2.1 installations expose identical AX structure. No new live GUI
observation, trusted-host validation, or real WeChat receive/send is claimed.
The findings ledger [tracks that distinction](../isolation/findings.md).

### Host selection is verified; conversation rows are not

The host-selection rule above was checked against a real 4.2.1 installation
on the owner's machine, across several read-only observations. Which process
exposed the window varied between observations, which is exactly why the rule
follows the observed window instead of the bundle name. The connector now
selects that host and reads the version from the client bundle.

Three findings, at the confidence they were actually reached:

1. **Verified.** In the WeChat 4.2.1 family processes, the accessibility
   surface exposed no `AXRow`, `AXOutlineRow`, `AXCell`, `AXList`,
   `AXTable`, `AXTextArea`, or `AXTextField` at all. The only window that was
   exposed was a login panel (5 buttons and 2 static texts, frame 280x280).
   No conversation row and no message row was observed. No conversation
   label, contact name, message body, or draft was read at any point.
2. **未验证.** Whether an **already open** conversation can be read is still
   unverified. It could not be confirmed, without activating or focusing a
   window, that a chat window was open at the time of the observation, so
   this must not be written up as "AX provably cannot read chat". It is an
   open question, not a negative result.
3. **Version-scoped.** This is a 4.2.1 observation. It does not generalise to
   other WeChat versions, and the client's version was deliberately left
   untouched.

A separate observation showed the client was signed in (the menu bar offered
`退出登录"…"`) and that the chat features exist (the `窗口` menu offered
`聊天`, `通讯录`, `收藏`, `朋友圈`), while `AXWindows` exposed none of those
windows. That is consistent with the 4.x interface being drawn outside the
accessibility surface, but it is not proof: the same absence would look
identical if the window simply had not been open.

Treat "the connector reaches the right process" as a necessary condition,
never as evidence that a conversation can be read. If the conversation list is
not exposed on the accessibility surface, the connector keeps reporting
`accessibility_tree_unavailable`, which is the honest outcome.

Synthetic fixtures cover ready and blocked structural evidence, missing and
incomplete trees, and pause even when rows exist. `RecoveryTracker` is a
bounded, in-memory contract with at most eight state changes and a terminal
failed state. It neither repairs the host nor resumes conversation operations.
Host isolation, occupancy, recovery, identity stability, and real receive/send
remain **未验证**. A structural or hosted test pass does not substitute for
owner evidence through `emo audit isolation --mode host`. Any future live
conversation acceptance requires a separately authorized change and isolated
host; it is not part of this release.

### Independent channel-plugin migration seam

The current crate remains a self-contained implementation of
`emo_core::Channel` / `DesktopConnector` behind the unified channel interface.
The item-88 v1 draft does not require speculative core changes or a manifest in
this crate. An independent plugin artifact can later expose the same behavior
through the host `Channel` adapter while retaining this crate's fixture suite as
the reference migration test:

- Declare `manifest_version: 1`, stable lowercase `id: wechat`, `display_name`,
  SemVer `version`, `plugin_type: channel`, `api_version: 1`,
  `protocol_version: 1`, inclusive `core_compatibility`, a relative executable
  `entrypoint`, SHA-256 `integrity`, closed `config_schema` (empty in v1),
  `permissions`, and `lifecycle`. Unknown fields or incompatible versions fail
  closed.
- `channel.receive_text` is mandatory. `channel.send_text` is optional; if
  declared, it requires `send_scope: conversation` and explicit daemon
  authorization. These are capability declarations, not grants. v1 rejects
  attachments.
- Keep `network_domains` as review metadata, never as a firewall claim. Express
  secrets solely as `credential_variables` containing environment-variable
  names; non-secret settings use `environment_variables`. Never include
  credential values, paths to private data, or message bodies.
- Use independently installed executable artifacts from an explicit local path
  or an emo-bundled package, atomic installation, disabled-by-default and
  `on_demand` lifecycle, graceful shutdown, and bounded restart. Loading enabled
  metadata must not spawn a process; the first channel request starts a child.
  Enable/disable/remove happen with the daemon stopped under its lock, require a
  daemon restart to apply, and have no hot reload. Corrupt, tampered, or
  symlinked packages fail closed; disabled plugins retain no process or
  meaningful runtime memory.
- Carry transient body bytes over versioned newline-delimited JSON on stdio;
  the host retains policy, channel ownership, message handling, and writes. The
  plugin crash boundary must not change the metadata-only envelope/log or the
  no-persistence invariant. No public listener, inbound webhook, cloud relay,
  automatic download/execution, or isolation bypass is introduced.

These are migration requirements, not claims that a plugin package or live
WeChat host has been validated. Official API/compliance and human/platform
isolation remain adapter-specific obligations in either packaging model.

Tencent's terms prohibit third-party automation of WeChat-family software.
Account warnings, feature restrictions, or bans are possible. This connector is
opt-in, unofficial, and not an official API. The owner is responsible for
reviewing the current terms and deciding whether to enable it.
