# Stage-1 verification harness

Two commands make the stage-1 acceptance line repeatable and auditable:

```sh
scripts/dev/verify-channel.sh  <channel> [options]
scripts/dev/verify-harness.sh  <harness> [options]
```

Both commands run inside a temporary `HOME` and `EMO_HOME`, print one citable
evidence line per phase, and remove the temporary directory unless `--keep` is
given. `verify-harness.sh` additionally keeps the work directory as evidence
when a daemon process survives SIGKILL or the process table cannot be read.
Credential **values** are never printed or written to any file; only the names
of missing variables are reported.

Every emo child process gets a constructed environment: the launcher removes
every inherited exported variable, then exports a short, explicit allowlist.
Nothing is inherited. That is structural, not a blocklist: a variable that is
not named on the allowlist cannot reach a child, so adding a new channel
credential or a new Harness path override never requires editing these scripts.
The launcher exports the values itself and `exec`s the command, so a credential
value never appears in a wrapper's argv (`env NAME=value …` is not used). It
lives only in the shell's memory and the child's environment.

## Channel matrix

| `channel` | Status in this change | Required environment variables | Target format |
| --- | --- | --- | --- |
| `mock` | Runs offline everywhere | none | ignored (`verify-conversation`) |
| `feishu` | Ready when credentials exist; real round trip not executed here | `EMO_FEISHU_APP_ID`, `EMO_FEISHU_APP_SECRET` (recommended: `EMO_FEISHU_BOT_OPEN_ID`) | Feishu chat id (`oc_...`) |
| `dingtalk` | Ready when credentials exist; real round trip not executed here | `EMO_DINGTALK_CLIENT_ID`, `EMO_DINGTALK_CLIENT_SECRET` (optional: `EMO_DINGTALK_ROBOT_CODE`) | `user:<staff_id>` or `group:<open_conversation_id>` |
| `qq` | Ready when credentials exist; real round trip not executed here | `EMO_QQ_APP_ID`, `EMO_QQ_CLIENT_SECRET` | `user:<user_openid>` or `group:<group_openid>` |
| `wecom` | Ready when credentials exist; real round trip not executed here | `EMO_WECOM_BOT_ID`, `EMO_WECOM_BOT_SECRET` | `user:<userid>` or `group:<chatid>` |
| `wechat` | Ready on an unlocked, isolated macOS session with Accessibility permission | `EMO_WECHAT_DESKTOP=1`, `EMO_WECHAT_DESKTOP_ALLOWED_TARGETS` | target id from `emo desktop-conversations` |
| `discord` | Ready when credentials exist; real round trip not executed here | `EMO_DISCORD_BOT_TOKEN` (optional: `EMO_DISCORD_MESSAGE_CONTENT`, default `1`) | `channel:<snowflake_id>` |
| `telegram` | Ready when credentials exist; real round trip not executed here | `EMO_TELEGRAM_BOT_TOKEN` | `chat:<numeric_chat_id>` or `chat:<numeric_chat_id>:topic:<topic_id>` |
| `slack` | Ready when credentials exist; real round trip not executed here | `EMO_SLACK_APP_TOKEN`, `EMO_SLACK_BOT_TOKEN` | `channel:<channel_id>` or `dm:<app_dm_id>` |

The target formats are not guesses: they are the formats that
`crates/emo-channel-discord/src/channel.rs` / `transport.rs`
(`channel:<snowflake>`), `crates/emo-channel-telegram/src/channel.rs`
(`conversation_id` builds `chat:{id}[:topic:{thread}]`) and
`crates/emo-channel-slack/src/channel.rs` (`conversation_id` builds
`channel:{id}` or `dm:{id}`, and `parse_destination` accepts exactly those two
prefixes) consume.

Discord (Gateway WebSocket), Telegram (`getUpdates` long polling), and Slack
(Socket Mode) all receive over an **outbound** connection from this machine, so
none needs a public ingress, a public listener, or a relay. The Discord Gateway
URL is fixed in the channel crate; there is no environment endpoint override
(the ws://127.0.0.1 test seam exists only in Rust unit tests). Discord
additionally needs the Message Content intent when
`EMO_DISCORD_MESSAGE_CONTENT=1` (the default). Slack additionally needs the app
token with `connections:write`, the bot token with event and `chat:write`
scopes, and the bot invited to the target channel.

The script checks only that the required variables are present; token format is
left to emo itself (`EMO_TELEGRAM_BOT_TOKEN` as `numeric-id:secret`, Slack
tokens with the `xapp-` / `xoxb-` prefix, a Discord bot token). A malformed
value fails later in `phase=daemon-channel-connect` (exit `4`), naming the
channel but never the value.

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

For `--loopback`, the synthetic service writes a receipt containing only names,
sizes, and SHA-256 digests. The script requires `result=accepted`, the exact
reply body hash/size, `reply_to == inbound_message_id`, the inbound marker hash,
`env_required_present=true` (this channel's synthetic credential names reached
the service's environment), `env_foreign_absent=true` (no other channel's
credential name did), and `credential_in_argv=false` (the service's own argv
holds no credential value). The receipt contains neither marker nor any
credential value and is itself scanned for both markers.

### Evidence tiers — do not collapse them

The harness distinguishes four different claims. They are not interchangeable:

1. **`mock` (offline fixture).** The real `emo` CLI and the fixture daemon
   (`emo-verify-fixture`) run the full orchestration in-process: send marker,
   `emo recv` exact-match, `emo send --reply-to`, stop, leak scan. The fixture
   independently records the outbound body hash, size, target, and reply link.
   This proves the client/daemon/IPC contract and the scanner, **not** any
   channel. It needs no credentials and no network.
2. **`--loopback` (synthetic live orchestration).** The real `emo` CLI talks to a
   synthetic daemon service (`scripts/dev/lib/loopback-daemon.py`) over a Unix
   socket, using the *live* branch of this script: the same allowlist, target
   parsing, `recv` marker match, `send`/`SentRef` path, receipt checks, and
   scans. The service injects its own synthetic credentials, never reads the
   operator's, never opens a network connection, and writes only a
   names/hashes receipt. This proves the live orchestration and the
   credential-environment boundary. It does **not** exercise a channel crate,
   a platform API, or real account addressing. It is not "the channel works".
   Every shared success line carries an explicit mode tag:
   `phase=daemon-channel-connect … mode=loopback` and
   `VERIFY PASS channel=… mode=loopback`; real runs print `mode=live` and the
   offline fixture prints `mode=mock`, so a tier-2 line cannot be mistaken for
   a tier-3 line.
3. **Live `daemon-committed` (real platform configured).** The receive leg
   proves the daemon's ring holds a message whose text equals the exact marker
   and that the channel reports `connected=true`; it does not prove which real
   account sent it. The reply leg proves `emo send` reached the daemon and the
   daemon returned a `SentRef` with the expected body size. It does **not**
   prove platform acceptance, `reply_to` honoring, or peer visibility.
4. **`peer-really-received`.** Only a second real account reading the reply back
   proves delivery. This harness never performs that leg and never claims it.

Without real credentials and a second real account, tiers 3 and 4 remain
**unverified**. Tier 1 is fully self-tested; tier 2 is covered by the offline
self-test's loopback case.

### Who sends the inbound marker

emo uses official **outbound** APIs only. It cannot impersonate a user or drive a
real account, so the first leg is deliberately external:

- Set `EMO_VERIFY_PEER_SEND_CMD` to a shell command that sends the marker from a
  second, real account. The marker, target, and channel arrive in
  `EMO_VERIFY_PEER_MARKER`, `EMO_VERIFY_PEER_TARGET`, and `EMO_VERIFY_CHANNEL`;
  the marker is not interpolated into the command string.
- Otherwise the command prints the marker and waits for a human to send it from
  a real account. `--non-interactive` turns that wait into a failure.

Without real credentials and a second real account, the live `daemon-committed`
and `peer-really-received` tiers remain **unverified**. The offline `mock` tier
and the synthetic loopback tier are fully self-tested; neither is evidence that
a real channel works.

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
writes wherever those variables point. To keep that hermetic, every child gets
a constructed environment containing only:

`HOME`, `PATH`, `EMO_HOME`, `EMO_BIN`, `EMO_MCP_BIN`, `EMO_DAEMON_BIN`,
`TMPDIR`, `LANG`.

`PATH` points at an empty directory, so no `claude`/`codex` binary on the
operator's `PATH` can influence detection, and `TMPDIR` points inside the work
directory. Because the environment is constructed rather than filtered, it does
not matter how many override variables emo later reads (`XDG_CONFIG_HOME`,
`GEMINI_CLI_HOME`, `KIMI_CODE_HOME`, `GOOSE_PATH_ROOT`,
`PI_CODING_AGENT_DIR`, `T3CODE_HOME`, `CLINE_MCP_SETTINGS_PATH`, the
`EMO_*_CONFIG_PATH` family, every channel credential, …): none of them can reach
the child. Proxy and CA variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`,
`NO_PROXY`, `SSL_CERT_FILE`, …) are likewise not inherited, so an isolated run
does not silently route through an operator proxy. In particular, no emo child
reads or writes a Harness config under the operator's real `$HOME` or
`EMO_HOME`.

The scripts themselves create their work directory under the host `TMPDIR`; the
emo children are then pointed at a `TMPDIR` inside that work directory.

## Offline self-test (wired into `just check`)

`just check` includes the `verify-selftest` recipe, so CI and every local
completion gate run the offline self-test. The recipe builds only the two
binaries it drives and binds the run to them:

```sh
cargo build -q -p emo-cli -p emo-testkit --bins
scripts/dev/verify-channel.sh --self-test --bin-dir target/debug
```

It needs no credentials and no network. The Harness runs are operator commands,
not part of the gate:

```sh
scripts/dev/verify-harness.sh claude-code
scripts/dev/verify-harness.sh codex
scripts/dev/verify-harness.sh generic
```

`--self-test` runs every offline case, each in its own constructed-environment
child:

1. **happy path** — a full `mock` flow: must print
   `VERIFY PASS channel=mock mode=mock` and exit `0`;
2. **negative control** — the fixture deliberately writes the inbound marker to
   a disposable `leak-canary.log` inside the temporary home. The script must
   fail at the leak scan, print `落盘检查 FAIL`, name the hit path, and exit `7`.
   If it passes instead, the self-test fails;
3. **env-isolation** — the driver sets `EMO_VERIFY_NEGATIVE_CONTROL=1` and
   `EMO_VERIFY_LEAK_PATH` pointing outside the scan root in the **child's**
   environment. Those names are not on the allowlist, so the fixture never sees
   them: the run must exit `0` and the outside file must not exist. This is the
   regression test for the earlier false PASS, where an inherited variable could
   turn the fixture into a leak writer outside the scanned roots;
4. **env-wrapper (argv shim)** — a probe alone cannot tell the old
   `env -i NAME=value` launcher from the current one: both deliver the value
   through the child's environment and the child's own argv is clean either
   way. The self-test therefore puts an `env` shim first on `PATH` that records
   its own argv, and runs both mechanisms:
   - **positive control, old mechanism:** `env -i …` resolved through `PATH`
     must leave the synthetic value in the shim's argv log (and the probe's own
     `argv_hit` stays `0`, which is why the shim is needed). If the shim does
     not see the leak, the detector is broken and the self-test fails;
   - **current mechanism:** the probe must see the value's SHA-256 in its
     environment, its own argv (`$0`, positional args, `ps -o args=`) must stay
     clean, and the shim log must be **absent** — the current launcher spawns
     no `env`, so nothing can put the value in a wrapper's argv;
5. **loopback** — `discord --loopback` drives the real `emo` CLI against the
   synthetic loopback service. Its connect line and `VERIFY PASS` line must both
   carry `mode=loopback`, it must pass `phase=loopback-receipt`, and it must
   report `credential_in_argv=false`;
6. **missing credentials** — `discord`, `telegram`, and `slack` with no
   credentials must exit `3` and name only their own variables.

Loopback and the env-wrapper probe require `python3` (standard library only);
`--self-test` fails with exit `3` if it is absent.

Inner exit codes are passed through: if the happy path fails with `4`/`5`/`6`,
`--self-test` exits with that same code after printing the inner log. Code `8`
means the self-test found a semantic violation (unexpected success, missing
required strings, the env-isolation case leaking, the env-wrapper shim seeing
the value in a wrapper argv or failing to see it in the old-mechanism control,
a loopback line missing `mode=loopback`, or a loopback receipt mismatch), not
that the leak scan itself ran.

The fixture comes from `crates/emo-testkit`; the loopback service is the
Python file in this directory:

```sh
cargo build -p emo-testkit --bin emo-verify-fixture
```

The negative-control write is a synthetic marker in a temporary directory that
is deleted on exit. It exists only to prove the scanner fails closed; it is
never enabled for a live channel run.

## Options

Common:

- `--bin-dir DIR` — where `emo`, `emo-mcp`, and `emo-daemon` live (defaults to
  `target/release`, then `target/debug`, then `PATH`). `mock` needs the
  `emo-verify-fixture` there; `--loopback` needs `emo` and `python3`.
- `--keep` — keep the temporary home and logs for inspection.

Channel:

- `--target ID` — conversation id (or `EMO_VERIFY_TARGET`). With `--loopback`
  it defaults to a synthetic, channel-shaped target, so no operator input is
  needed.
- `--timeout SECONDS` — inbound wait, default `300`.
- `--non-interactive` — fail rather than wait for an operator.
- `--loopback` — synthetic-only live-orchestration branch (see evidence tier 2).
  Valid only for a real channel id, not `mock`, and not with
  `--negative-control`. It never reads the operator's credentials, never
  contacts a platform, and never sends a real message.
- `--list` — print the channel/credential matrix.
- `--self-test` — run the offline happy path, negative control, env-isolation,
  env-wrapper, loopback, and missing-credential cases.
- `--negative-control` — internal; only valid with `mock`.

Environment knobs (all non-negative integers, validated before any work):

- `EMO_VERIFY_TIMEOUT` — inbound marker wait (same as `--timeout`), default `300`;
- `EMO_VERIFY_CONNECT_TIMEOUT` — daemon/socket/connect wait, default `60`;
- `EMO_VERIFY_STOP_GRACE` (harness) — seconds to wait for a clean stop before
  force-stopping, default `20`;
- `EMO_VERIFY_KILL_GRACE` (harness) — seconds to wait after SIGTERM before
  SIGKILL, default `5`.

A non-integer value exits `2`; nothing is started.

Harness:

- `--list` — print the Harness matrix.

## Exit codes

Codes `0`, `2`, and `3` mean the same thing in both scripts. Higher numbers are
script-specific and never overlap, so a code cannot be misread as another tool's
meaning.

| Code | Both scripts |
| --- | --- |
| `0` | all phases passed |
| `2` | usage error: bad option, missing channel/harness/target, missing `jq`, or a non-integer timeout/grace knob |
| `3` | missing credentials (`--non-interactive`, required names absent), or a required binary/tool not found (`emo`, emo component, `jq`, `python3`) |

`verify-channel.sh`:

| Code | Meaning |
| --- | --- |
| `4` | daemon start/connect failure: the daemon never became usable, `emo doctor` did not confirm no message persistence, or the channel never reached `connected=true` (a malformed credential value fails here, after presence alone passed) |
| `5` | inbound marker not received before the timeout, or `--non-interactive` with no peer command |
| `6` | reply send failed or returned no `SentRef` |
| `7` | leak scan found a marker on disk or in diagnostics |
| `8` | evidence drift: `SentRef` size mismatch, fixture body/target/reply-to mismatch, or a loopback receipt mismatch |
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

- `stop-command(exit=N)` — `emo-daemon stop` itself returned non-zero. A
  non-zero stop command is a failure **even when** the process and socket are
  already gone;
- `process-alive(pid=...)` — the process is still running;
- `socket-remains(path=...)` — the socket file survived;
- `process-enumeration-failed` — the process table could not be read.

On the first three the run force-stops the daemon it started (SIGTERM, then
SIGKILL after `EMO_VERIFY_KILL_GRACE`) before failing, so a failed run does not
leave an orphan holding a deleted home. Only if the process survives even
SIGKILL is the work directory kept, with the pid and a `kill -TERM <pid>`
remediation printed.

If process enumeration itself fails, the state is **unknown**, not "no
process": the run reports `process-enumeration-failed`, kills nothing, deletes
nothing, and keeps the work directory with a `cleanup: process state UNKNOWN`
message naming it. Treating an unreadable table as empty would risk deleting a
home still owned by a live daemon or killing the wrong process.

## Safety notes

- No credential values are printed, written to the temporary home, or placed in
  any process's argv by these scripts. Children see at most the credentials of
  the single channel under test, because their environment is built from an
  allowlist and exported rather than passed to `env` as arguments.
- **Scanned roots:** the entire temporary `$FAKE_HOME` (task-fact database,
  WAL/SHM, capability file, logs, fixture/daemon log), the diagnostics
  directory, the children's `TMPDIR`, the fixture's `evidence.json`, the
  loopback `receipt.json` (names and hashes only), and captured `emo doctor`
  stdout. Both markers are searched in every regular file.
- **Not scanned, by design:**
  - `$WORK/peer/send.out` and `send.err` — output of the operator's own
    outbound send command, which may legitimately echo the marker it is sending;
    it is operator tooling, not an emo artifact;
  - the `--self-test` driver transcripts under `$WORK/selftest/` — they quote
    the synthetic markers and hit paths by construction, and the deliberate
    old-mechanism control writes the synthetic probe value into
    `argv-old.log` to prove the shim can see a wrapper argv leak;
  - platform-side storage and the far side of a live channel.
- The scanner ignores symlinks, sockets, and FIFOs and reads regular files only.
- Matching is **literal byte substring** only. Base64, compression, sharding, or
  other encodings of a marker would not be detected.
- The receive leg matches the marker with a **literal substring test**
  (`contains`), then requires `message_id` to exist; it is not a fuzzy or
  normalized comparison.
- The negative control proves that a literal marker written **inside the scanned
  roots** is detected. It does not prove the scan-root set is complete, and it
  does not detect copies written outside those roots. External
  `EMO_VERIFY_NEGATIVE_CONTROL` / `EMO_VERIFY_LEAK_PATH` cannot widen it, because
  the constructed environment keeps them out of the fixture's environment.
- `scripts/dev/verify-harness.sh` never runs a live Harness session, and no emo
  child it starts reads or writes the operator's real `$HOME` or `EMO_HOME`.
