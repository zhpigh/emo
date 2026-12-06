# Stage-1 verification harness

Two commands make the stage-1 acceptance line repeatable and auditable:

```sh
scripts/dev/verify-channel.sh  <channel> [options]
scripts/dev/verify-harness.sh  <harness> [options]
```

Both commands run inside a temporary `HOME` and `EMO_HOME`, print one citable
evidence line per phase, and remove the temporary directory unless `--keep` is
given. Credential **values** are never printed or written to any file; only the
names of missing variables are reported.

## Channel matrix

| `channel` | Status in this change | Required environment variables | Target format |
| --- | --- | --- | --- |
| `mock` | Runs offline everywhere | none | ignored (`verify-conversation`) |
| `feishu` | Ready when credentials exist; real round trip not executed here | `EMO_FEISHU_APP_ID`, `EMO_FEISHU_APP_SECRET` (recommended: `EMO_FEISHU_BOT_OPEN_ID`) | Feishu chat id (`oc_...`) |
| `dingtalk` | Ready when credentials exist; real round trip not executed here | `EMO_DINGTALK_CLIENT_ID`, `EMO_DINGTALK_CLIENT_SECRET` (optional: `EMO_DINGTALK_ROBOT_CODE`) | `user:<staff_id>` or `group:<open_conversation_id>` |
| `qq` | Ready when credentials exist; real round trip not executed here | `EMO_QQ_APP_ID`, `EMO_QQ_CLIENT_SECRET` | `user:<user_openid>` or `group:<group_openid>` |
| `wecom` | Ready when credentials exist; real round trip not executed here | `EMO_WECOM_BOT_ID`, `EMO_WECOM_BOT_SECRET` | `user:<userid>` or `group:<chatid>` |
| `wechat` | Ready on an unlocked, isolated macOS session with Accessibility permission | `EMO_WECHAT_DESKTOP=1`, `EMO_WECHAT_DESKTOP_ALLOWED_TARGETS` | target id from `emo desktop-conversations` |

Each run performs, in order:

1. credential-presence check (names only);
2. `emo-daemon` start in a temporary `EMO_HOME`, with `emo doctor` confirming
   `no message persistence: PASS` and the channel reporting `connected=true`;
3. an inbound marker with a unique run id;
4. a daemon-side `emo recv --json` match on that exact marker (not a log grep);
5. a reply with a second marker through `emo send --reply-to <message_id>`;
6. a scan of every regular file under the temporary home (database, WAL,
   capability, logs, config) and of captured CLI diagnostics for **both**
   markers; any hit fails the run and prints the path;
7. a clean daemon stop.

For `mock`, the fixture also proves the reply body: it records only the SHA-256
of the outbound text and the reply target, and the script checks both.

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

The setup child runs with an empty `PATH` and with every channel credential
variable removed, so neither a stray `claude`/`codex` binary nor an operator
credential can change the result.

## Offline CI self-test (including the negative control)

Build once, then run the harness without credentials or network access:

```sh
cargo build --workspace
scripts/dev/verify-channel.sh --self-test
scripts/dev/verify-harness.sh claude-code
scripts/dev/verify-harness.sh codex
scripts/dev/verify-harness.sh generic
```

`--self-test` runs two full `mock` flows:

1. the happy path, which must print `VERIFY PASS channel=mock` and exit `0`;
2. the negative control, where the fixture deliberately writes the inbound
   marker to a disposable `leak-canary.log` inside the temporary home. The
   script must fail at the leak scan, print `落盘检查 FAIL`, name the hit path,
   and exit `7`. If it passes instead, the self-test fails.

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
- `--self-test` — run the offline happy path and negative control.
- `--negative-control` — internal; only valid with `mock`.

Harness:

- `--list` — print the Harness matrix.

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | all phases passed |
| `2` | usage error, missing target, or missing `jq` |
| `3` | missing/invalid credential variables or binaries |
| `4` | daemon start/connect failure |
| `5` | inbound marker not received before the timeout |
| `6` | reply send failed |
| `7` | leak scan found a marker on disk or in diagnostics |
| `8` | evidence drift (SentRef size or fixture body hash mismatch) |
| `9` | daemon did not stop cleanly |

## Safety notes

- No credential values are printed, written to the temporary home, or passed in
  argv by these scripts.
- The temporary home is scanned for both markers; logs, the task-fact database,
  WAL/SHM files, the capability file, and CLI diagnostics are all included.
- The scanner ignores symlinks, sockets, and FIFOs and reads regular files only.
- `scripts/dev/verify-harness.sh` never runs a live Harness session and never
  writes to the operator's real `$HOME` or `EMO_HOME`.
