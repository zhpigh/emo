# emo-cli

`emo` is the fallback interface and install helper. It never owns a channel.

## Commands

```text
emo setup [--dry-run] [--acknowledge-project-overrides] [--skip-harness <id>] \
          [--strict] [--config-only]
emo status
emo channels
emo plugin list
emo plugin info <id>
emo plugin install <local-package-directory>
emo plugin enable <id>
emo plugin disable <id>
emo plugin remove <id>
emo send --channel feishu --to <chat_id> --text <text>
emo send --channel feishu --to <chat_id> --text-stdin
emo send --channel feishu --to <chat_id> --file <path-inside-EMO_SEND_ROOT>
emo send --channel dingtalk --to user:<staff_id> --text <text>
emo send --channel dingtalk --to group:<open_conversation_id> --text <text>
emo send --channel qq --to user:<user_openid> --text <text>
emo send --channel qq --to group:<group_openid> --text <text>
emo send --channel discord --to channel:<channel_id> --text <text>
emo send --channel wecom --to user:<userid> --text <text>
emo send --channel wecom --to group:<chatid> --text <text>
printf '%s\n%s' '<json-header>' '<body>' | emo send --channel email
emo send --channel slack --to dm:<app_dm_id> --text <text>
emo desktop-status --connector wechat
emo wechat login [--no-qr]
emo wechat logout
emo send --channel whatsapp --to <opaque-contact-ref> --text <text>
emo send --channel mastodon --to mention:<account_id> --reply-to mention:<account_id>:<status_id> --text <text>
emo send --channel telegram --to chat:<numeric_chat_id> --text <text>
emo send --channel slack --to channel:<channel_id> --text <text>
emo send --channel line --to user:U<userId> --text <text>
emo approve-line-send <operation_id> [--yes]
emo send --channel viber --to user:<viber_user_id> --text <text>
emo recv [--conversation <id>] [--after <message_id>] [--limit N] \
         [--wait] [--timeout SECONDS] [--wait-id ID] [--ids-only] [--json]
emo cancel-wait --wait-id <id>
emo connections [--connection <connection_id>]
emo doctor [--offline [--json] [--channel <id> ...]]
emo email discover <address> [--json]
emo email discover - [--json]
emo email discover [--json]
emo audit isolation [--mode static|host] [--source-root <path>] [--trace-dir <path>] \
                    [--guard <path>] [--baseline <path>] [--out <path>] \
                    [--fail-on-violation]
```

All commands accept global `--home <path>` or `EMO_HOME`. Daemon-backed
commands start the daemon if it is not already reachable. The explicit
`doctor --offline` mode is the exception and never starts or contacts a daemon.
The first runtime channel packages are `feishu` and `wecom`; the other channel
adapters keep their host-native environment load path in this slice.

Sending is denied by default. Set `EMO_ALLOW_SEND=1` in the daemon environment
and configure explicit channel/conversation allowlists before using `send`.
Installing or enabling a channel plugin does not authorize sending. Attachment
sends remain disabled for v1 channel plugins.

`emo email discover <address> [--json]` is another exception: it uses only the
compiled-in static provider registry, does not start the daemon, make network
requests, or write to `EMO_HOME`. Its results are **not live verified** and
always require user confirmation before any future account setup. Use
`emo email discover - [--json]` or omit the address to read one line from stdin.
Stdin accepts up to 254 address bytes (the SMTP path limit minus its enclosing
angle brackets), excluding an LF or CRLF line ending. Discovery completes after
Enter without waiting for EOF; an unterminated line is accepted at EOF. An open
producer that supplies no complete line fails after five seconds. Embedded
controls and trailing data in the same read or queued before/during the
trailing-data drain are rejected; bytes delivered only after the drain observes
no queued data (EAGAIN for an already-nonblocking stdin) are not inspected. The
CLI never changes the inherited stdin descriptor's flags. Stdin keeps the
address out of `emo`'s argument vector. Supplying the address as a positional
argument may expose it through local process listings, shell history, or
auditing tools. The process that supplies stdin may have its own exposure.

`recv` reads the daemon's memory ring only. It cannot replay expired or
pre-restart messages. Default human output is terminal-escaped text. `--json`
emits the shared envelope; combining it with `--ids-only` selects a distinct
reference-only payload with no text-bearing message fields, including when used
with `--wait`. It does not write received bodies to disk.

With `--wait`, `recv` waits inside the daemon for the next matching message or
the deadline. `--timeout` is in seconds; a deadline returns success with
`timed_out: true`. Supply `--wait-id` to make the wait cancellable from another
process, then run `emo cancel-wait --wait-id <id>`. The daemon bounds active
waiters, timeout length, and wait-id length; see
[ADR 0011](../adr/0011-shared-access-layer.md).

Prefer `send --text-stdin` over `--text` so the body never enters argv or shell
history. Stdin is read before the daemon is contacted, is limited to the default
maximum message size plus one detection byte, must be valid non-empty UTF-8, and
must reach EOF within 30 seconds. A pipe that stays open past the deadline fails
without starting or contacting the daemon; trailing bytes beyond the size limit
are rejected rather than truncated:

```sh
printf '%s' 'message body' | emo send --channel feishu --to '<chat_id>' --text-stdin
```

`connections` prints daemon-owned Webhook diagnostics as JSON. It reports
`disabled`, `needs_ingress`, `needs_permission`, `ready`, and `degraded`, plus
adapter availability and effective capabilities. It never prints credentials or
message content and never collapses an unverified profile into “connected”. See
[emo-webhook](emo-webhook.md) for the user-owned gateway contract.

`send --file` requires `EMO_SEND_ROOT` to be set to an allowed directory. The
path is canonicalized and must stay inside that root; symlink escapes are
rejected. It reads the file into `SecretBytes` and sends base64 over IPC. The
daemon does not write outbound bodies to disk.

Email sends read one bounded JSON header line and the body from stdin. The
header is either `{"from":"owner@example.test","to":["friend@example.test"],"subject":"..."}`
or `{"draft":"email:draft:..."}`; the bytes after the first newline are the body.
`--email-json`, `--text`, `--to`, `--reply-to`, and `--file` are rejected for
email, keeping recipients, subjects, attachment metadata, credentials, tokens,
and bodies out of process argv. Headers are limited to 64 KiB and bodies to
the channel's bounded input size. To keep body bytes out of shell history,
provide them through stdin from another program rather than a command-line
string. The first call prepares and prints an opaque, short-lived draft without
sending; repeat the call with the identical stdin body and `{"draft":"..."}`
header to deliver. The draft binds the request and prevents replay, but is not
an approval capability. The owner-configured per-account recipient allowlist
is the destination catalog, and an empty list fails closed. Every external
send, including text-only and allowlisted mail, requires explicit per-send
owner approval. No trustworthy owner-provenance broker is currently
configured, so Harness, CLI, and raw IPC approval attempts fail closed with
`human_approval_unavailable`; a TTY, typed phrase, or caller-supplied string is
never proof of human approval. The future integration point is a separate
owner-only broker that binds a single-use, expiring approval to the exact
operation, destination, body hash, and attachment labels and never returns its
approval secret through a Harness-facing API. For review, `emo email approve
--draft -` accepts the handle on one bounded stdin line rather than argv; it
reviews the prepared metadata and still fails closed without approval.

DingTalk, QQ, and WeCom send targets require an explicit `user:` or `group:`
prefix so the adapter can choose the correct API. Discord requires
`channel:<channel_id>` for both guild text channels and DMs; a bare id is
rejected. Discord file sends are not implemented. WeCom
is the `wecom` / 企业微信 channel; WeChat (`wechat` / `微信`) is a
separate opt-in connector. The official WeChat path is the Tencent iLink
beta direct-text channel: `emo wechat login` asks the resident daemon to
fetch the official QR code, draws it in the terminal and prints the URL as
a fallback, then polls until the owner scans (and, if the phone asks for
it, types the verification number read from `/dev/tty`). The bot token is
installed in daemon memory only and never crosses IPC; `emo wechat logout`
revokes and zeroizes it. Outbound iLink text still fails closed: every send
must go through the daemon `prepare_send` plus one exact, single-use approval. The
personal WeChat 4.2.1 desktop AX connector is not a message channel: it never
lists, reads, receives, or sends, and the daemon does not load it, so
`emo desktop-status --connector wechat` currently reports that the connector
is not configured rather than a runtime detection state.
Rejected desktop list/read commands retain their JSON fields and exit nonzero;
`--desktop-target-label` is retained for compatibility, not to enable sending.
Telegram text targets use `chat:<numeric_chat_id>`; forum topics use
`chat:<numeric_chat_id>:topic:<topic_id>`. Replies append `:<message_id>` to
the exact conversation id, so cross-topic replies are rejected. LINE supports
explicit text push to `user:U<userId>`, `group:C<groupId>`, or `room:R<roomId>`.
Receive is unavailable and daemon reply is rejected because LINE requires a
public HTTPS webhook and public ingress/cloud relays are paused; file
send/download are unsupported. Mastodon text targets use `mention:<account_id>`
and require a same-account reply reference `mention:<account_id>:<status_id>`;
file sends are unsupported. Viber text targets use `user:<viber_user_id>` and
must exactly match `EMO_VIBER_ALLOWED_RECEIVERS`; replies, files, and downloads
are unsupported, and receive remains blocked pending owner-approved public HTTPS
webhook ingress.

WhatsApp Cloud text targets are the scoped opaque contact reference learned
from that contact's inbound message, never a phone number. The daemon resolves
the reference in memory to a canonical `phone:<8-15 decimal digits>` target
that must exactly match `EMO_WHATSAPP_ALLOWED_RECIPIENTS` with
`EMO_WHATSAPP_SEND_AUTHORIZED=true`. Every send needs one explicit single-use
approval bound to the canonical destination and the body hash, so the CLI
prints an `approval_pending` preview and the owner repeats the exact command
with its `approval_id` and `confirmation_code`. A reference the daemon does not
know, and a reference whose 24-hour customer-service window has closed, both
fail closed. File sends are rejected before file access and daemon startup, and
replies are unsupported.

`emo whatsapp gateway` starts the owner-operated callback edge as a separate
loopback-only process, and `emo whatsapp doctor` verifies the owner's
configuration and, with `--callback-url`, one synthetic challenge. Neither
prints a secret, a phone number, or a message body.

`emo send --channel line` prepares an exact pending operation. In an interactive
owner session it retrieves and prints the destination and full content, escaping
backslashes, all controls, line/paragraph separators, and Unicode 16.0 format
controls (General Category `Cf`, including ZERO WIDTH SPACE/JOINER/NON-JOINER and
the reserved deprecated U+206A–U+206F formatting range) so the preview is visible
and unambiguous. If stdin or
stderr is not a visible terminal, it leaves the operation pending, prints only
metadata plus the `emo approve-line-send <operation_id>` command, and never
fetches or prints the body. Approval requires `EMO_LINE_SEND_CONFIRMATION_KEY`
in the owner terminal; `--yes` skips only the prompt and still requires both
stdin and stderr to be visible terminals and still renders the exact pending
operation before signing. The daemon enforces a single-use, operation-bound
confirmation with a monotonic five-minute default expiry for every LINE send,
so direct IPC, MCP, and scripted CLI calls cannot bypass it. Its confirmation IPC
wait covers the LINE HTTP deadline plus margin; a post-submission timeout,
response-body failure, unparseable success response, ambiguous non-200 HTTP
status (including 5xx), or malformed/mismatched/unexpected confirmation IPC
response surfaces as the content-free `delivery_outcome_unknown` error (typed as
`EmoError::DeliveryOutcomeUnknown`), not an invitation to retry or reapprove.
If the exact channel or destination grant is revoked or unavailable after
preparation, confirmation surfaces the distinct
`EmoError::ChannelAuthorizationRevoked`; the approval is consumed, no budget is
charged, and the adapter is not called. Malformed, expired, or replayed proof
remains a separate confirmation rejection, and fresh preparation fails closed
until the owner restores and reviews the grant.
The preview neutralizes the full bidi-control set, including deprecated
U+206A–U+206F.
If LINE accepts the push but the daemon cannot store its sent fact, that is still
a success: the IPC client returns the distinguishable `sent_but_recording_failed`
body, and the CLI prints the authoritative sent reference with an explicit
do-not-retry warning instead of claiming rejection. See
[emo-channel-line](emo-channel-line.md).

## JSON output

`status`, `channels`, `send`, `recv`, `recv --wait`, and `cancel-wait` support a
stable JSON envelope with `ok`, exactly one of `data`/`error`, and `meta`
(`protocol`, `operation`, `request_id`). JSON successes are written to stdout;
JSON failures are written to stderr and leave stdout empty. Human diagnostics
always use stderr. Error codes and exit codes are defined in
[ADR 0011](../adr/0011-shared-access-layer.md).

`setup`, `doctor`, and desktop inspection commands retain their existing
presentation and are outside the Phase 1 shared envelope.
Only Feishu and WeCom currently have runtime channel plugin wrappers; the other
base adapters are loaded host-native from the daemon environment.

## setup

`emo setup` is the one-command onboarding path. It is non-interactive and
idempotent: unchanged files are not rewritten, existing config/guide
permissions cannot be widened, unrelated JSON/TOML is preserved, and comments
in Codex TOML survive through `toml_edit`.

Setup is split into a read-only planning phase and a transactional apply phase:

0. `--skip-harness <id>` excludes a client from the run. An excluded client
   is not detected at all: its config is never read and never written, and it
   gets no skill file, so a malformed or ambiguous config for an excluded
   client cannot block the run. An unknown adapter id fails the run instead
   of silently doing nothing. A detected client with an ambiguous config
   (multiple supported config files, or gptme runtime/local sibling layers) is
   isolated by default: its files are left byte-for-byte unchanged,
   `HarnessReport.skipped_reason` records why, and the healthy clients are
   still written. The same policy applies to a differing user-scope `emo`
   entry in Antigravity: `--strict` instead fails the whole run before any
   write. Without a known absolute command, dry-run reports the comparison as
   unverified; missing or invalid official configs are still skipped.
1. `plan` validates absolute `CLAUDE_CONFIG_DIR`/`CODEX_HOME` values, checks
   prerequisites, detects Harnesses, and parses configs into the exact bytes
   to write. Malformed configs other than Antigravity's fail here.
2. `apply` proves `$EMO_HOME/facts.db` exists, is nonzero, and has the
   `task_facts` schema, takes an exclusive cross-process `$EMO_HOME/setup.lock`,
   verifies the schema again under the lock, rechecks supported project-layer
   overrides, then writes. An exclusively created lock is set to `0600` on its
   open fd; an existing lock can only be tightened. The setup guard explicitly
   unlocks on drop, even if another process still has an inherited duplicate
   of that fd. This does not affect the separate daemon home lock.
   Configs and guides recheck
   existence, identity, contents, mode and ownership through the held parent
   just before rename. The check and rename are separate syscalls, not an
   atomic compare-and-swap. On failure setup rolls back actual mutations only,
   using their commit-time preimages. Undo checks bytes through the retained
   output fd (even for a write-only guide), and checks identity and attributes
   at the name relative to the held parent without following links. Linux
   `O_PATH` and macOS `O_SEARCH` directory handles do not require listing the
   directory. A target that no longer matches is left alone and reported. The last rollback check and
   unlink or replace are also separate operations. In `--config-only`
   mode no daemon is started, so apply initializes the same store schema itself
   under the lock instead of requiring the daemon to have done it.

For detected Pi, T3 Code, gptme and Antigravity installs, planning and the pre-write recheck
inspect only the bounded project scopes documented in the
[Harness subsystem](emo-harness.md#emo-harness). A known `emo` shadowing or
disablement fails closed unless `--acknowledge-project-overrides` is supplied;
acknowledgment preserves the project file and prints an explicit warning that
user-scope setup does not guarantee effective project behavior. Planning records
the exact bytes of those layers and apply aborts before any write if they
changed, so an acknowledgment cannot authorize a different state than the one
reviewed. Workspace file/parent symlinks are rejected before contents are read,
and T3 Code's final effective-settings symlink also fails closed.

Pi honors absolute `PI_CODING_AGENT_DIR` as `<dir>/mcp.json`, and T3 Code honors
absolute `T3CODE_HOME` as `<home>/userdata/settings.json`; the corresponding
exact `EMO_*` file override wins. Invalid or empty native values fail with
content-free diagnostics. gptme's project detection includes explicit
`auto_start = false`; an absent optional value is not classified as an explicit
project override, and emo writes `auto_start = true` in the user-scope entry.

Prerequisite checks:

- Unix platform (emo uses Unix domain sockets).
- `emo-mcp` resolves from `EMO_MCP_BIN`, an executable sibling of the running
  `emo`, then `PATH`. The planned command must be an absolute executable path;
  relative overrides and relative PATH hits fail before any write.
- `emo-daemon` resolves from `EMO_DAEMON_BIN`, a sibling, or `PATH`.
- `$EMO_HOME` is reported `UNVERIFIED` during planning and becomes `ok` only
  after the daemon has initialized the task-fact store.

Ordinary setup checks the same-home daemon's desktop contract
(`wechat_detection_only_v1`), then launches the exact `emo-mcp` command in the
plan with the planned `EMO_HOME`.
Along with MCP `initialize` and `tools/list` discovery, it requires the
versioned [MCP desktop contract declaration](emo-mcp.md#protocol). It checks
compatibility, not executable identity or protection against later file
replacement. It then revalidates the daemon on the connection used for
`ListChannels`. Any daemon or MCP verification failure exits nonzero before
writing config, skills or guides or reporting ready.

`--config-only` skips both probes and the channel summary. It initializes the
store and writes **unverified** configs without launching MCP or contacting the
daemon. Rerun ordinary setup before connecting a Harness.

Automated Harness integrations write changed contents via temporary file and
rename. Existing configs and guides keep their owner/group and are capped at
`0600` and `0644` respectively; new guides also honor umask. Ordinary user-scope
config symlinks are canonicalized so the link survives. Antigravity rejects
symlinked targets and parent directories. Project-config inspection never
follows workspace file/parent symlinks, and a T3 Code effective-settings
symlink is rejected because that file is both project evidence and a write
target:

- Claude Code: the user config gets `mcpServers.emo`. With
  `CLAUDE_CONFIG_DIR` set, the config is
  `$CLAUDE_CONFIG_DIR/.claude.json` and the skill is
  `$CLAUDE_CONFIG_DIR/skills/emo/SKILL.md`; otherwise they are
  `~/.claude.json` and `~/.claude/skills/emo/SKILL.md`.
- Codex: `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`) gets
  `[mcp_servers.emo]`; the guide is written to
  `$CODEX_HOME/skills/emo/SKILL.md`. A missing `CODEX_HOME` is created by the
  atomic write path. When the `codex` Harness plugin is installed and enabled,
  its declarative plan replaces the built-in planner; the CLI still authorizes
  only these two exact paths and requires the proposed MCP entry to use the
  planned command, empty args and exact `EMO_HOME`. It keeps the original
  snapshots and the pre-first-write recheck for the same transactional apply.
- Every setup also writes `$EMO_HOME/GUIDE.md`.

The [Harness registry](emo-harness.md) also installs user-scope MCP entries for Gemini CLI, Qwen Code, current Kimi Code CLI, Cline CLI, the JSON-based OpenHands CLI, Cursor, Junie CLI, Factory Droid, Amp and OpenCode, without skills. Amp requires an existing strict-JSON config. OpenCode default detection requires an existing strict-JSON config, while explicit `EMO_OPENCODE_CONFIG_DIR` may create `opencode.json` in an empty override directory; an existing `opencode.jsonc` makes that override ambiguous and aborts before any write. Their JSONC-capable directory/binary presence alone is not default detection evidence. `emo harness show` reports version/capability metadata and honest verification labels. See [detection rules and fallback](../install.md). Unknown tools are unsupported; no config is guessed.

When replacing binaries for an existing home, follow the
[same-home upgrade procedure](emo-channel-wechat-desktop.md#upgrade-an-existing-home)
before reconnecting Harnesses.

After writing, setup prints the configured channel ids. When none are
configured it lists the implemented registry and registry-generated credential
names; otherwise it lists implemented-but-not-configured ids. The fallback
send recipe and generated guide also derive their channel lists from
[emo-onboarding](emo-onboarding.md), including WeCom, the separate opt-in
WeChat connector, and outbound-only LINE. Setup prints manual steps for restarting each Harness and
restarting the daemon after credentials change. Configs contain the `emo-mcp`
command and `EMO_HOME`, never app secrets or message content.

`--dry-run` performs built-in detection and prerequisite reporting without
touching files, starting the daemon, validating a Harness plugin package, or
executing a Harness plugin. It marks `EMO_HOME` `UNVERIFIED` and labels a
generic recipe as a candidate rather than a usable recipe. It lists every
planned destination and the entry field **names** it would set, with
`(values omitted)`: the `emo-mcp` path, `EMO_HOME`, and credentials are never
echoed, and `$EMO_HOME/GUIDE.md` is shown symbolically.

## plugin

`emo plugin` manages explicit local packages only. Installation is disabled by
default. Enable, disable, and remove acquire the daemon's exclusive lock and
therefore require the daemon to be stopped; start it again after enabling.
There is no registry, downloader, installer hook, or manifest-driven shell
execution. See [plugin lifecycle](../plugins/lifecycle.md).

## audit isolation

`emo audit isolation` runs the read-only
[isolation audit](../isolation/README.md). It does not start the daemon,
contact a channel, change TCC state, unlock a session, take focus, or write
message content. Static mode is the default and produces a metadata-only JSON
report. `--mode host` adds explicit read-only probes and always fails closed
when required owner evidence is unverified, even without a guard or baseline;
the metadata report is still emitted before the nonzero exit. An explicit
`--guard` or `--baseline` makes the command blocking; `--fail-on-violation`
gates an ungated static run.

## doctor

`emo doctor` ensures the daemon is running, opens the task-fact database, and
fails if any forbidden content column exists. It prints:

```text
no message persistence: PASS
```

along with schema column count, task-fact count, ring message/byte counts,
capability-file privacy, channel capabilities, and the precise promise. It does
not print message bodies.

### Offline diagnostics

```sh
emo doctor --offline
emo doctor --offline --json
emo doctor --offline --json --channel feishu --channel wecom
```

Offline mode performs no daemon/process startup or network I/O. Secret fields
are presence-only except LINE's documented local pure credential-shape
validation, which never echoes values. It checks local configuration
completeness, credential reference presence, non-secret endpoint/value
constraints, file permissions, and the read-only task-fact schema invariant. It
reports `implemented`, `configured`, and `authorized` separately; authorization is always
`not_checked`. JSON schema version `1`, reason/remediation metadata, and the
full contract are documented in [emo-onboarding](emo-onboarding.md).

Exit codes are `0` healthy enabled items, `1` invalid enabled/unknown channel,
`2` incomplete offline evidence (missing store or uncheckpointed WAL), and `3`
local privacy/schema/permission failure. A missing store is not a privacy pass.
Offline inspection never creates `EMO_HOME`, sockets, or SQLite sidecars.

## Tests

Unit tests verify detection, Claude and Codex config writes, comment
preservation, absence of secrets, dry-run behavior, unknown-Harness fallback,
the missing-`emo-mcp` failure path, `CLAUDE_CONFIG_DIR` config/skill paths,
creation of a missing `CODEX_HOME`, symlink preservation, rollback after a
later write fails, refusal to write before the store schema exists (including a
zero-byte race), concurrent setup serialization, and that generated Harness
configs carry only `command`, `args`, and `EMO_HOME` with no message-content
fields and no message store. Binary-level tests prove a daemon-start failure
exits nonzero and leaves Harness config untouched. Offline-doctor tests prove a
fake daemon is never spawned, `EMO_HOME` and database bytes remain unchanged,
secret canaries never reach stdout/stderr, JSON keys and unknown-channel
reasons are stable, and partial configuration has field-level reasons. When the real `claude` or
`codex` CLI is installed, live checks prove `claude mcp get emo` reads a
non-default `CLAUDE_CONFIG_DIR` and `codex mcp get emo` reads a created missing
`CODEX_HOME`; otherwise those checks skip. The no-persistence invariant is also
covered by the `emo-store` architecture tests and the `emo-testkit` canary test.
`tests/json_binary.rs` additionally runs the real `emo` binary against a fake
channel to verify JSON/human stream separation, stable error codes, stdin sends,
cross-process wait cancellation, and absence of bodies from the isolated home.
