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
| `feishu` | Live observation only (requires reviewed plugin; see below) | `EMO_FEISHU_APP_ID`, `EMO_FEISHU_APP_SECRET` (recommended: `EMO_FEISHU_BOT_OPEN_ID`) | Feishu chat id (`oc_...`) |
| `dingtalk` | Live observation only; no dispatch or peer receipt | `EMO_DINGTALK_CLIENT_ID`, `EMO_DINGTALK_CLIENT_SECRET` (optional: `EMO_DINGTALK_ROBOT_CODE`) | `user:<staff_id>` or `group:<open_conversation_id>` |
| `qq` | Live observation only; no dispatch or peer receipt | `EMO_QQ_APP_ID`, `EMO_QQ_CLIENT_SECRET` | `user:<user_openid>` or `group:<group_openid>` |
| `wecom` | Live observation only (requires reviewed plugin; see below) | `EMO_WECOM_BOT_ID`, `EMO_WECOM_BOT_SECRET` | `user:<userid>` or `group:<chatid>` |
| `wechat` | Personal WeChat 4.2.1 desktop automation is not a message channel and the AX connector is not loaded by the daemon; live round trip is blocked, `--loopback` is synthetic only | No real credentials for `--loopback` | Synthetic target only |
| `discord` | Live observation only; no dispatch or peer receipt | `EMO_DISCORD_BOT_TOKEN` (optional: `EMO_DISCORD_MESSAGE_CONTENT`, default `1`) | `channel:<snowflake_id>` |
| `telegram` | Live observation only; no dispatch or peer receipt | `EMO_TELEGRAM_BOT_TOKEN` | `chat:<numeric_chat_id>` or `chat:<numeric_chat_id>:topic:<topic_id>` |
| `slack` | Live observation only; no dispatch or peer receipt | `EMO_SLACK_APP_TOKEN`, `EMO_SLACK_BOT_TOKEN` | `channel:<channel_id>` or `dm:<app_dm_id>` |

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

The `wechat` channel has no desktop-readiness phase. The daemon does not
register the macOS AX connector — its `wechat` provider is the official
Tencent iLink adapter — so `desktop-status --connector wechat` resolves to
`desktop_not_found` and can never report a ready state. The script records
`phase=desktop-readiness result=BLOCKED reason=ax_connector_not_registered`
and continues; the live path stops earlier with the same reason. A `wechat`
run therefore never proves AX detection readiness in either mode.

### What a result proves

- **Mock** uses the real CLI and fixture daemon. The fixture records the synthetic
  outbound hash, size, destination and reply link. This proves IPC, not an adapter.
- **Loopback** uses the real CLI and a fake Unix-socket service. The receipt must
  also match the channel, inbound hash, expected credential names and clean argv.
  `VERIFY PASS` is only printed for these two offline modes. Neither mode accesses
  an account or verifies a platform API.
- **Live** is observation only. A matched inbound (`observation=MATCHED`) is
  separate from `send=BLOCKED`, `peer_receipt=MISSING` and `round_trip=UNVERIFIED`.
  No live send path or trusted per-send approval surface exists here. A flag,
  environment variable, marker, inbound instruction, or `SentRef` is not an
  approval or independent peer readback. The legacy peer command is rejected
  before account access; the live daemon also runs with `EMO_ALLOW_SEND=0`.
  Feishu and DingTalk same-chat responses would not prove native referenced
  replies even in a separately authorized delivery test.

### Planning an authorized live observation

Use a trusted build, an authorized test account, `--target` and `--sender-hash`
(the expected SHA-256 of the adapter-specific sender identifier, independently
obtained, **not** learned from the event under test). Coordinate a fresh, unique
`EMO-VERIFY-in-` followed by 32 lowercase hex digits independently with the peer.
Supply that exact marker on **one newline-terminated stdin line**, not in argv,
shell history, files or transcripts. Interactive input is hidden. The verifier
never asks a peer to send, never runs a hook and never prints the marker.
Only arrange any external test action under its own separate authorization.

Matching requires a successful messages response, exact envelope source
(channel id), sender hash, conversation, text kind, and nonempty message id.
Use bare marker text in a DM when possible. Only one leading platform mention
and one ASCII space may be normalized: Feishu `@_user_1`, Slack `<@ID>` or
Discord `<@ID>`, with one envelope mention (matching ID for Slack/Discord).
This checks syntax, not bot identity. No general trimming, substring matching,
extra prose or other mention formats are accepted.

Live **Feishu and WeCom** additionally require `--plugin-package DIR` and
`--manifest-sha256 HEX`. Use a local package from a trusted build or reviewed
release. Obtain the manifest digest independently: hashing an unknown package
and accepting its own digest is not review. The manifest pins the executable.
The verifier checks the digest, id and channel type before install. The CLI
validates/copies the package into a newly created empty home (disabled); the
verifier rechecks the installed manifest before enabling just that id. No
package code is run in preflight; it needs no
credentials, discovery, network install or copy of an owner configuration.
Without the package or trusted digest the verifier stops before account access.

`just verify-observation` (also in `just check`) exercises the live branch against
an in-memory Unix-socket peer. It checks zero sends and hook calls, marker and
envelope mismatch controls, reviewed digest/identity rejection, and exclusive
installation/enablement with the real CLI. It never starts a channel plugin.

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
completion gate run the offline self-test. The gate uses Cargo's reported
artifact directory and checks that even executable overrides of all three
binaries cannot replace the built `emo`, `emo-mcp`, or `emo-verify-fixture`.
Standalone runs still honor the explicit `EMO_BIN`, `EMO_MCP_BIN`, and
`EMO_VERIFY_FIXTURE_BIN` overrides. With the default Cargo target directory,
to build and run manually:

```sh
cargo build -q -p emo-cli --bin emo -p emo-mcp --bin emo-mcp -p emo-testkit --bin emo-verify-fixture
scripts/dev/verify-channel.sh --self-test --bin-dir target/debug
```

To run only the cross-entry mock check:

```sh
scripts/dev/verify-channel.sh mock --mcp-stdio --bin-dir target/debug
```

The probe uses plain newline-delimited JSON-RPC (`initialize`,
`notifications/initialized`, `tools/list`, and `read_messages`). It compares
exact envelope metadata against `emo recv --ids-only --json` on the same
fixture socket before the existing explicit CLI reply. It never sends from
MCP or writes a transcript. Evidence includes hashes and counts, not bodies.
This proves the local mock path, not any Harness or official platform.

It needs no credentials and no network. The Harness runs are operator commands,
not part of the gate:

```sh
scripts/dev/verify-harness.sh claude-code
scripts/dev/verify-harness.sh codex
scripts/dev/verify-harness.sh generic
```

`--self-test` runs every offline case, each in its own constructed-environment
child:

1. **happy path** — a full `mock --mcp-stdio` flow: must report MCP/CLI
   agreement, print `VERIFY PASS channel=mock mode=mock` and exit `0`;
2. **negative controls** — changing one expected envelope field while keeping
   the message ID must fail the MCP comparison with exit `8` before any reply.
   Separately, the deliberate `leak-canary.log` in the temporary home must be
   named by the leak scan, which prints `落盘检查 FAIL` and exits `7`.
   An unexpected pass in either case fails the self-test;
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
- `--sender-hash`, `--plugin-package`, `--manifest-sha256` — see live preflight above.
- `--timeout SECONDS` — inbound wait, default `300`. Zero makes exactly one
  immediate non-waiting receive probe on a running daemon; no sleep or retry.
  The daemon-readiness and channel-connect probes use the same zero-budget rule.
- `--non-interactive` — refuse a terminal prompt. Live input must be supplied on stdin.
- `--loopback` — synthetic-only live-orchestration branch (see evidence tier 2).
  Valid only for a real channel id, not `mock`, and not with
  `--negative-control`. It never reads the operator's credentials, never
  contacts a platform, and never sends a real message.
- `--list` — print the channel/credential matrix.
- `--mcp-stdio` — `mock` only; requires `emo-mcp` and `python3` (standard library).
- `--self-test` — run the offline happy path (including MCP stdio), negative
  controls, env-isolation, env-wrapper, loopback, and missing-credential cases.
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
| `0` | requested observation or offline fixture completed; not a live round-trip pass |
| `2` | usage error: bad option, missing channel/harness/target, missing `jq`, or a non-integer timeout/grace knob |
| `3` | missing credentials (`--non-interactive`, required names absent), or a required binary/tool not found (`emo`, emo component, `jq`, `python3`) |

`verify-channel.sh`:

| Code | Meaning |
| --- | --- |
| `4` | daemon start/connect failure: the daemon never became usable, `emo doctor` did not confirm no message persistence, or the channel never reached `connected=true` (a malformed credential value fails here, after presence alone passed) |
| `5` | inbound marker not received with the expected envelope before timeout |
| `6` | synthetic reply failed or returned no `SentRef` |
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
  - the offline self-test driver transcripts and deliberate synthetic detector controls;
  - platform-side storage and the far side of a live channel.
- The scanner ignores symlinks, sockets, and FIFOs and reads regular files only.
- Matching is **literal byte substring** only. Base64, compression, sharding, or
  other encodings of a marker would not be detected.
- The negative control proves that a literal marker written **inside the scanned
  roots** is detected. It does not prove the scan-root set is complete, and it
  does not detect copies written outside those roots. External
  `EMO_VERIFY_NEGATIVE_CONTROL` / `EMO_VERIFY_LEAK_PATH` cannot widen it, because
  the constructed environment keeps them out of the fixture's environment.
- `scripts/dev/verify-harness.sh` never runs a live Harness session, and no emo
  child it starts reads or writes the operator's real `$HOME` or `EMO_HOME`.

## The COLLECTED_ENV expansion criterion

`scripts/dev/verify-channel.sh` guards every expansion of the `${COLLECTED_ENV[@]}`
array against `set -u`. The guard itself is `${COLLECTED_ENV[@]+"${COLLECTED_ENV[@]}"}`,
and the criterion that decides whether a given expansion needs such a guard is
the awk program inside the script's self-test.

The criterion is a static reader, so it cannot know the runtime values. The only
sound question it can answer is "does this expansion abort in SOME reachable
runtime state?". A form that aborts in no state is safe; a form that aborts in
some state has to be reported.

### The artifacts

| File | What it is |
| --- | --- |
| `verify-channel.sh` | The script. The criterion is the awk program in its self-test. |
| `extract-guard-criterion.sh` | Extracts the criterion **byte for byte** from the script, so what is tested is what ships. Also judges one form with `--form`. |
| `guard-matrix.tsv` | The measured matrix: one row per (prefix, operator, subscript kind, operand variant, variable state), with one column per interpreter. It is a checked-in measured artifact; the harness that measured it is not in the repository, so the matrix cannot be regenerated from this tree alone. What the repository can re-run is the derivation below. |
| `derive-guard-table.py` | Derives the `op_masks()` table in the criterion from the matrix, so the table cannot drift away from what bash does. |
| `test-guard-criterion.sh` | The negative controls: one per defect class, in positive/negative pairs. |
| `test-guard-criterion-mutants.sh` | Breaks one property of the criterion at a time and asserts the controls catch every break. |
| `measure-guard-controls.sh` | The runtime oracle for the controls: measures whether each control form really aborts, and fails when a control and the runtime disagree. |

Run them with `just guard-criterion-test`.

### How the criterion was measured

Two things have to be pinned down before a verdict means anything.

**Which interpreter.** The matrix names the interpreter by its absolute path.
On macOS, `bash` on `PATH` is `/opt/homebrew/bin/bash` (GNU bash 5.3) while
`/bin/bash` is the system bash 3.2, and the script runs under the latter on the
macOS CI lane. A harness that invokes an implicit `bash` measures 5.3 while
labelling the column "3.2", and the two columns end up measuring the same
interpreter.

**What "aborts" means.** The verdict is whether a marker line placed after the
form was reached, not the exit code. An expansion that fails with an
*arithmetic syntax error* (an element value such as `HOME=/usr/bin`) makes that
one command fail, but the error does not trigger `errexit`: the script keeps
running, and the final exit code is decided by the last command. An *unbound
variable* (an element value that is a non-numeric word, such as
`EMO_TOKEN=abc123`) really does abort. Reading the exit code instead of the
marker conflates the two whenever the expansion happens to be the last command
of the script.

Every form is written **literally** into its own script file and executed.
Passing a form as a `bash -c` argument lets the shell re-interpret the
quoting, so the form under test would not be the form that runs.

**Which states are reachable.** The state space is a cross product: the target
array's state and the other variable's state are independent, so every
combination is measured. The target array is *always* assigned, because
`verify-channel.sh` assigns `COLLECTED_ENV` before it expands it — "the
target does not exist" is not a reachable state, and the criterion holds the
protected array in the `empty` and `full` states and never in the `unset` one.

Building the two state lists one after the other instead measures their
*union*, and then the "other variable is unset" case writes no setup line at
all — which leaves the *target* unset too. Under `set -u` that makes
`${#COLLECTED_ENV[@]}` abort with `unbound variable`, an abort caused by the
harness rather than by the form under test.
