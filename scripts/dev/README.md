# Stage-1 verification harness

Two commands make the stage-1 acceptance line repeatable and auditable:

```sh
scripts/dev/verify-channel.sh  <channel> [options]
scripts/dev/verify-harness.sh  <harness> [options]
```

Both commands run inside a temporary `HOME` and `EMO_HOME`, print one citable
evidence line per phase, and remove the temporary directory unless `--keep` is
given (or, for `verify-harness.sh`, a daemon process survived SIGKILL; then the
work directory is kept as evidence). Credential **values** are never printed or written to any file; only the
names of missing variables are reported.

Every child process is started with `env -i` plus a short, explicit allowlist.
Nothing is inherited. That is structural, not a blocklist: a variable that is
not named on the allowlist cannot reach a child, so adding a new channel
credential or a new Harness path override never requires editing these scripts.

## Channel matrix

| `channel` | Status in this change | Required environment variables | Target format |
| --- | --- | --- | --- |
| `mock` | Runs offline everywhere | none | ignored (`verify-conversation`) |
| `feishu` | Ready when credentials exist; real round trip not executed here | `EMO_FEISHU_APP_ID`, `EMO_FEISHU_APP_SECRET` (recommended: `EMO_FEISHU_BOT_OPEN_ID`) | Feishu chat id (`oc_...`) |
| `dingtalk` | Ready when credentials exist; real round trip not executed here | `EMO_DINGTALK_CLIENT_ID`, `EMO_DINGTALK_CLIENT_SECRET` (optional: `EMO_DINGTALK_ROBOT_CODE`) | `user:<staff_id>` or `group:<open_conversation_id>` |
| `qq` | Ready when credentials exist; real round trip not executed here | `EMO_QQ_APP_ID`, `EMO_QQ_CLIENT_SECRET` | `user:<user_openid>` or `group:<group_openid>` |
| `wecom` | Ready when credentials exist; real round trip not executed here | `EMO_WECOM_BOT_ID`, `EMO_WECOM_BOT_SECRET` | `user:<userid>` or `group:<chatid>` |
| `wechat` | Ready on an unlocked, isolated macOS session with Accessibility permission | `EMO_WECHAT_DESKTOP=1`, `EMO_WECHAT_DESKTOP_ALLOWED_TARGETS` | target id from `emo desktop-conversations` |
| `telegram` | Ready when credentials exist; real round trip not executed here | `EMO_TELEGRAM_BOT_TOKEN` | `chat:<numeric_chat_id>` or `chat:<numeric_chat_id>:topic:<topic_id>` |
| `slack` | Ready when credentials exist; real round trip not executed here | `EMO_SLACK_APP_TOKEN`, `EMO_SLACK_BOT_TOKEN` | `channel:<channel_id>` or `dm:<app_dm_id>` |

The target formats are not guesses: they are the formats that
`crates/emo-channel-telegram/src/channel.rs` (`conversation_id` builds
`chat:{id}[:topic:{thread}]`) and
`crates/emo-channel-slack/src/channel.rs` (`conversation_id` builds
`channel:{id}` or `dm:{id}`, and `parse_destination` accepts exactly those two
prefixes) consume.

Telegram (`getUpdates` long polling) and Slack (Socket Mode) both receive over
an outbound connection, so neither needs a public ingress. Slack additionally
needs the app token with `connections:write`, the bot token with event and
`chat:write` scopes, and the bot invited to the target channel.

The script checks only that the required variables are present; token format is
left to emo itself (`EMO_TELEGRAM_BOT_TOKEN` as `numeric-id:secret`, Slack
tokens with the `xapp-` / `xoxb-` prefix). A malformed value fails later in
`phase=daemon-channel-connect`, naming the channel but never the value.

Each run performs, in order:

1. credential-presence check (names only);
2. `emo-daemon` start in a temporary `EMO_HOME`, with `emo doctor` confirming
   `no message persistence: PASS` and the channel reporting `connected=true`;
3. an inbound marker with a unique run id;
4. a daemon-side `emo recv --json` match on that exact marker (not a log grep);
5. a reply with a second marker through `emo send --reply-to <message_id>`;
6. a scan of the temporary home, diagnostics, the children's `TMPDIR`, the
   fixture evidence file, and captured CLI diagnostics for **both** markers;
   any hit fails the run and prints the path;
7. a clean daemon stop.

For `mock`, the fixture also proves the reply body: it records only the SHA-256
of the outbound text and the reply target, and the script checks both.

### What the live path does and does not prove

The live receive leg proves that the daemon's ring contains a message whose text
equals the exact marker, and that the channel reports `connected=true`; it does
not prove which real account sent it. The live reply leg proves that `emo send`
reached the daemon and that the daemon returned a `SentRef` with the expected
body size. It does **not** prove that the platform accepted the message, that
`reply_to` was honored, or that the peer account saw anything. Proving delivery
needs a second real account reading the message back, which this harness does
not do.

### Who sends the inbound marker

emo uses official **outbound** APIs only. It cannot impersonate a user or drive a
real account, so the first leg is deliberately external:

- Set `EMO_VERIFY_PEER_SEND_CMD` to a shell command that sends the marker from a
  second, real account. The marker, target, and channel arrive in
  `EMO_VERIFY_PEER_MARKER`, `EMO_VERIFY_PEER_TARGET`, and `EMO_VERIFY_CHANNEL`;
  the marker is not interpolated into the command string.
- Otherwise the command prints the marker and waits for a human to send it from
  a real account. `--non-interactive` turns that wait into a failure.

Without real credentials and a second real account, the live send/receive/reply
phases remain **unverified**. The offline `mock` path is fully self-tested.

## Harness matrix

| `harness` | Detection seed in the temporary `HOME` | Artifact validated |
| --- | --- | --- |
| `claude-code` | `.claude/` | `.claude.json` strict JSON schema, `0600`, skill file, MCP tool table |
| `codex` | `.codex/` | `config.toml` strict TOML schema (`python3` + `tomllib`), `0600`, skill file, MCP tool table |
| `generic` | none | no guessed Claude/Codex config, manual recipe names `emo-mcp`, shared `GUIDE.md`, MCP tool table |

The MCP check launches the exact command written into the config and asserts
`initialize.serverInfo.name == "emo"` plus the required tool set:
`list_channels`, `list_conversations`, `read_messages`, `send_message`,
`desktop_status`, `list_desktop_conversations`, `read_desktop_conversation`.

### Isolation

`emo setup` reads Harness and channel configuration from the environment and
writes wherever those variables point. To keep that hermetic, every child runs
under `env -i` with only:

`HOME`, `PATH`, `EMO_HOME`, `EMO_BIN`, `EMO_MCP_BIN`, `EMO_DAEMON_BIN`,
`TMPDIR`, `LANG`.

`PATH` points at an empty directory, so no `claude`/`codex` binary on the
operator's `PATH` can influence detection, and `TMPDIR` points inside the work
directory. Because the environment is constructed rather than filtered, it does
not matter how many override variables emo later reads (`XDG_CONFIG_HOME`,
`GEMINI_CLI_HOME`, `KIMI_CODE_HOME`, `GOOSE_PATH_ROOT`,
`PI_CODING_AGENT_DIR`, `T3CODE_HOME`, `CLINE_MCP_SETTINGS_PATH`, the
`EMO_*_CONFIG_PATH` family, every channel credential, …): none of them can reach
the child. In particular, no emo child reads or writes a Harness config under
the operator's real `$HOME` or `EMO_HOME`.

The scripts themselves create their work directory under the host `TMPDIR`; the
emo children are then pointed at a `TMPDIR` inside that work directory.

## Offline CI self-test (including the negative control)

Build once, then run the harness without credentials or network access:

```sh
cargo build --workspace
scripts/dev/verify-channel.sh --self-test
scripts/dev/verify-harness.sh claude-code
scripts/dev/verify-harness.sh codex
scripts/dev/verify-harness.sh generic
```

`--self-test` runs three full `mock` flows, each in its own `env -i` child, and
then two offline credential-presence assertions (Telegram and Slack must exit
`3` with no credentials and name only their variables):

1. **happy path** — must print `VERIFY PASS channel=mock` and exit `0`;
2. **negative control** — the fixture deliberately writes the inbound marker to
   a disposable `leak-canary.log` inside the temporary home. The script must
   fail at the leak scan, print `落盘检查 FAIL`, name the hit path, and exit `7`.
   If it passes instead, the self-test fails;
3. **env-isolation** — the driver sets `EMO_VERIFY_NEGATIVE_CONTROL=1` and
   `EMO_VERIFY_LEAK_PATH` pointing outside the scan root in the **child's**
   environment. Those names are not on the allowlist, so the fixture never sees
   them: the run must exit `0` and the outside file must not exist. This is the
   regression test for the earlier false PASS, where an inherited variable could
   turn the fixture into a leak writer outside the scanned roots.

Inner exit codes are passed through: if the happy path fails with `4`/`5`/`6`,
`--self-test` exits with that same code after printing the inner log. Code `8`
means the self-test found a semantic violation (unexpected success, missing
required strings, or the env-isolation case leaking), not that the leak scan
itself ran.

`--self-test` requires the fixture built from `crates/emo-testkit`:

```sh
cargo build -p emo-testkit --bin emo-verify-fixture
```

The negative-control write is a synthetic marker in a temporary directory that
is deleted on exit. It exists only to prove the scanner fails closed; it is
never enabled for a live channel run.

## Options

Common:

- `--bin-dir DIR` — where `emo`, `emo-mcp`, and `emo-daemon` live (defaults to
  `target/release`, then `target/debug`, then `PATH`).
- `--keep` — keep the temporary home and logs for inspection.

Channel:

- `--target ID` — conversation id (or `EMO_VERIFY_TARGET`).
- `--timeout SECONDS` — inbound wait, default `300`.
- `--non-interactive` — fail rather than wait for an operator.
- `--list` — print the channel/credential matrix.
- `--self-test` — run the offline happy path, negative control, env-isolation, and missing-credential cases.
- `--negative-control` — internal; only valid with `mock`.

Harness:

- `--list` — print the Harness matrix.

## Exit codes

Codes `0`, `2`, and `3` mean the same thing in both scripts. Higher numbers are
script-specific and never overlap, so a code cannot be misread as another tool's
meaning.

| Code | Both scripts |
| --- | --- |
| `0` | all phases passed |
| `2` | usage error: bad option, missing channel/harness/target, or missing `jq` |
| `3` | missing or unusable credential variables **or** required binaries |

`verify-channel.sh`:

| Code | Meaning |
| --- | --- |
| `4` | daemon start/connect failure (including a channel that never reaches `connected=true`) |
| `5` | inbound marker not received before the timeout, or `--non-interactive` with no peer command |
| `6` | reply send failed or returned no `SentRef` |
| `7` | leak scan found a marker on disk or in diagnostics |
| `8` | evidence drift (SentRef size or fixture body hash mismatch) |
| `9` | daemon did not stop cleanly |

`verify-harness.sh`:

| Code | Meaning |
| --- | --- |
| `10` | `emo setup` or the follow-up `emo doctor` failed |
| `11` | generated config/skill did not match the expected schema |
| `12` | the configured MCP command failed or exposed the wrong tool table |
| `13` | the daemon did not stop cleanly |

### `phase=stop` failure modes

`verify-harness.sh` decides that the daemon stopped only when **both** its
process (matched by `emo-daemon run --home <EMO_HOME>`) and its socket are gone.
A mismatch is reported as one or more of:

- `stop-command(exit=N)` — `emo-daemon stop` itself returned non-zero;
- `process-alive(pid=...)` — the process is still running;
- `socket-remains(path=...)` — the socket file survived.

On any of these the run force-stops the daemon it started (SIGTERM, then SIGKILL
after a grace period) before failing, so a failed run does not leave an orphan
holding a deleted home. Only if the process survives even SIGKILL is the work
directory kept, with the pid and a `kill -TERM <pid>` remediation printed.

## Safety notes

- No credential values are printed, written to the temporary home, or passed in
  argv by these scripts. Children see at most the credentials of the single
  channel under test, because their environment is built from an allowlist.
- **Scanned roots:** the entire temporary `$FAKE_HOME` (task-fact database,
  WAL/SHM, capability file, logs, fixture/daemon log), the diagnostics
  directory, the children's `TMPDIR`, the fixture's `evidence.json`, and
  captured CLI stdout. Both markers are searched in every regular file.
- **Not scanned, by design:**
  - `$WORK/peer/send.out` and `send.err` — output of the operator's own
    outbound send command, which may legitimately echo the marker it is sending;
    it is operator tooling, not an emo artifact;
  - the `--self-test` driver transcripts under `$WORK/selftest/` — they quote the
    synthetic markers and hit paths by construction;
  - platform-side storage and the far side of a live channel.
- The scanner ignores symlinks, sockets, and FIFOs and reads regular files only.
- Matching is **literal byte substring** only. Base64, compression, sharding, or
  other encodings of a marker would not be detected.
- The negative control proves that a literal marker written **inside the scanned
  roots** is detected. It does not prove the scan-root set is complete, and it
  does not detect copies written outside those roots. External
  `EMO_VERIFY_NEGATIVE_CONTROL` / `EMO_VERIFY_LEAK_PATH` cannot widen it, because
  `env -i` keeps them out of the fixture's environment.
- `scripts/dev/verify-harness.sh` never runs a live Harness session, and no emo
  child it starts reads or writes the operator's real `$HOME` or `EMO_HOME`.
