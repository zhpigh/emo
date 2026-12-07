#!/usr/bin/env bash
# One command proves a Harness configuration was written correctly and that
# the configured emo MCP server exposes the emo tool table. It runs entirely in
# a temporary HOME/EMO_HOME and needs no channel credentials or network access.
set -euo pipefail

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
# shellcheck source=lib/verify-common.sh
. "$SCRIPT_DIR/lib/verify-common.sh"

EXIT_USAGE=2
EXIT_BINARY=3
# Harness-only phase codes live above the channel script's range so the same
# number never means two different things across the two tools.
EXIT_SETUP=10
EXIT_SCHEMA=11
EXIT_MCP=12
EXIT_STOP=13

STOP_GRACE="${EMO_VERIFY_STOP_GRACE:-20}"
KILL_GRACE="${EMO_VERIFY_KILL_GRACE:-5}"
case "$STOP_GRACE" in
    ''|*[!0-9]*) die "$EXIT_USAGE" "EMO_VERIFY_STOP_GRACE must be a non-negative integer" ;;
esac
case "$KILL_GRACE" in
    ''|*[!0-9]*) die "$EXIT_USAGE" "EMO_VERIFY_KILL_GRACE must be a non-negative integer" ;;
esac

usage() {
    cat <<'EOF'
Usage: scripts/dev/verify-harness.sh <harness> [options]

Harnesses: claude-code, codex, generic

Options:
  --bin-dir DIR   Directory containing emo, emo-mcp, and emo-daemon (default:
                  target/release, then target/debug, then PATH)
  --keep          Keep the temporary HOME/EMO_HOME after the run
  --list          Print the Harness matrix
  -h, --help      Show this help

The command seeds only the Harness detection path it is verifying, then runs
`emo setup` with a constructed environment: every inherited exported variable
is removed, then a fixed allowlist is exported (HOME, EMO_HOME, PATH, TMPDIR,
LANG, EMO_DAEMON_BIN, EMO_MCP_BIN, EMO_BIN). Nothing is inherited, so no
channel credential and no Harness path override can reach the child, and no
value is placed in a process argv. It validates the generated config strictly,
launches the command named in that config over stdio MCP, and requires the emo
tool table.
EOF
}

list_matrix() {
    cat <<'EOF'
harness      detection seed              validated artifact
claude-code  $HOME/.claude/              $HOME/.claude.json (strict JSON) + MCP tool table
codex        $HOME/.codex/               $HOME/.codex/config.toml (strict TOML) + MCP tool table
generic      none                       no guessed config, manual recipe printed, MCP tool table
EOF
}

HARNESS=""
BIN_DIR="${EMO_BIN_DIR:-}"
KEEP=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --bin-dir)
            [ "$#" -ge 2 ] || die "$EXIT_USAGE" "--bin-dir needs a value"
            BIN_DIR="$2"
            shift 2
            ;;
        --keep) KEEP=1; shift ;;
        --list) list_matrix; exit 0 ;;
        -h|--help) usage; exit 0 ;;
        -*) die "$EXIT_USAGE" "unknown option: $1" ;;
        *)
            if [ -n "$HARNESS" ]; then
                die "$EXIT_USAGE" "only one harness may be given"
            fi
            HARNESS="$1"
            shift
            ;;
    esac
done

case "$HARNESS" in
    claude-code|codex|generic) ;;
    "") usage >&2; die "$EXIT_USAGE" "missing harness" ;;
    *) die "$EXIT_USAGE" "unknown harness: $HARNESS (see --list)" ;;
esac

REPO_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)
if [ -z "$BIN_DIR" ]; then
    if [ -x "$REPO_ROOT/target/release/emo" ]; then
        BIN_DIR="$REPO_ROOT/target/release"
    elif [ -x "$REPO_ROOT/target/debug/emo" ]; then
        BIN_DIR="$REPO_ROOT/target/debug"
    fi
fi

require_command jq || die "$EXIT_USAGE" "jq is required for JSON evidence parsing"
if [ "$HARNESS" = codex ]; then
    python3 -c 'import tomllib' >/dev/null 2>&1 ||
        die "$EXIT_BINARY" "python3 with tomllib is required for strict Codex TOML validation"
fi

EMO_BIN=$(resolve_binary emo EMO_BIN "$BIN_DIR") ||
    die "$EXIT_BINARY" "emo binary not found; build with cargo build --workspace or set EMO_BIN/--bin-dir"
EMO_BIN=$(absolute_path "$EMO_BIN")
MCP_BIN=$(resolve_binary emo-mcp EMO_MCP_BIN "$BIN_DIR") ||
    die "$EXIT_BINARY" "emo-mcp binary not found; build with cargo build --workspace or set EMO_MCP_BIN/--bin-dir"
MCP_BIN=$(absolute_path "$MCP_BIN")
DAEMON_BIN=$(resolve_binary emo-daemon EMO_DAEMON_BIN "$BIN_DIR") ||
    die "$EXIT_BINARY" "emo-daemon binary not found; build with cargo build --workspace or set EMO_DAEMON_BIN/--bin-dir"
DAEMON_BIN=$(absolute_path "$DAEMON_BIN")

WORK=$(mktemp -d "${TMPDIR:-/tmp}/emo-verify-harness.XXXXXX") ||
    die "$EXIT_USAGE" "could not create a temporary work directory"
HOME_DIR="$WORK/home"
EMO_HOME="$WORK/emo"
DIAG="$WORK/diagnostics"
TMP_DIR="$WORK/tmp"
mkdir -p "$HOME_DIR" "$EMO_HOME" "$DIAG" "$TMP_DIR"

case "$HARNESS" in
    claude-code) mkdir -p "$HOME_DIR/.claude" ;;
    codex) mkdir -p "$HOME_DIR/.codex" ;;
    generic) ;;
esac

# Harness detection must come only from the seeded directory, never from a
# binary that happens to be on the operator's PATH. The empty directory is a
# valid PATH with no executables in it.
CHILD_PATH="$WORK/empty-bin"
mkdir -p "$CHILD_PATH"

# Every child gets a constructed environment: all inherited exported variables
# are removed, then this fixed allowlist is exported. This is structural rather
# than a blocklist: a variable that is not named here cannot reach a child no
# matter how many new channel credentials or Harness path overrides emo grows
# later. Values are exported in the shell and exec'd, never placed in argv.
CHILD_ENV=(
    "HOME=$HOME_DIR"
    "PATH=$CHILD_PATH"
    "EMO_HOME=$EMO_HOME"
    "EMO_BIN=$EMO_BIN"
    "EMO_MCP_BIN=$MCP_BIN"
    "EMO_DAEMON_BIN=$DAEMON_BIN"
    "TMPDIR=$TMP_DIR"
    "LANG=${LANG:-C}"
)

run_tool() {
    (cd -- "$HOME_DIR" && run_isolated "${CHILD_ENV[@]}" "$@")
}

# Enumerate the PIDs whose command line is exactly this daemon's `run --home`.
# `emo setup` detaches the daemon, so there is no pidfile to read; the command
# line is the only durable identity. Matching is a literal substring test, not
# a regex, so paths containing regex metacharacters are safe.
#
# Returns 0 when the process table was read successfully (ENUMERATED_PIDS may
# still be empty) and 1 when it could not be read. Callers must treat 1 as
# "unknown", never as "no process": deleting or force-killing on an unknown
# process table could orphan or kill the wrong daemon.
enumerate_daemon_pids() {
    ENUMERATED_PIDS=""
    local table enumerated
    table=$(ps -axo pid=,args= 2>/dev/null) || return 1
    [ -n "$table" ] || return 1
    enumerated=$(printf '%s\n' "$table" | awk -v needle="$DAEMON_BIN run --home $EMO_HOME" '
        {
            pid = $1
            line = $0
            sub(/^[[:space:]]*[0-9]+[[:space:]]+/, "", line)
            # Anchor at the start: this awk process itself carries the needle in
            # its own argv, and ps would otherwise match it as a false daemon.
            if (index(line, needle) == 1) print pid
        }
    ' | sort -u) || return 1
    ENUMERATED_PIDS="$enumerated"
    return 0
}

# Try to stop the daemon and report exactly what failed. Returns 0 only when
# the process and the socket are gone and the stop command itself succeeded.
# Sets STOP_FAILURES to a space-separated list of `stop-command(...)`,
# `process-alive(...)`, `socket-remains(...)`, and
# `process-enumeration-failed`.
stop_setup_daemon() {
    STOP_FAILURES=""
    local cmd_rc=0
    local waited=0
    run_tool "$DAEMON_BIN" stop --home "$EMO_HOME" >"$DIAG/stop.out" 2>"$DIAG/stop.err" || cmd_rc=$?
    while [ "$waited" -lt "$STOP_GRACE" ]; do
        if ! enumerate_daemon_pids; then
            STOP_FAILURES="process-enumeration-failed"
            return 1
        fi
        if [ -z "$ENUMERATED_PIDS" ] && [ ! -S "$EMO_HOME/run/emo.sock" ]; then
            # Process and socket are gone. A non-zero stop command is still a
            # contract failure, not a pass (S6).
            [ "$cmd_rc" -eq 0 ] && return 0
            STOP_FAILURES="stop-command(exit=$cmd_rc)"
            return 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
    if ! enumerate_daemon_pids; then
        STOP_FAILURES="process-enumeration-failed"
        return 1
    fi
    if [ "$cmd_rc" -ne 0 ]; then
        STOP_FAILURES="$STOP_FAILURES stop-command(exit=$cmd_rc)"
    fi
    if [ -n "$ENUMERATED_PIDS" ]; then
        STOP_FAILURES="$STOP_FAILURES process-alive(pid=$(printf '%s' "$ENUMERATED_PIDS" | tr '\n' ',' | sed 's/,$//'))"
    fi
    if [ -S "$EMO_HOME/run/emo.sock" ]; then
        STOP_FAILURES="$STOP_FAILURES socket-remains(path=$EMO_HOME/run/emo.sock)"
    fi
    [ -z "$STOP_FAILURES" ]
}

# Force-stop the daemons this run started: SIGTERM, then SIGKILL after a grace
# period. Returns 0 when none remain, 1 when something survived even KILL, and
# 1 without killing anything when the process table cannot be read.
force_stop_setup_daemon() {
    local pid waited
    enumerate_daemon_pids || return 1
    [ -n "$ENUMERATED_PIDS" ] || return 0
    for pid in $ENUMERATED_PIDS; do
        kill -TERM "$pid" 2>/dev/null || true
    done
    waited=0
    while [ "$waited" -lt "$KILL_GRACE" ]; do
        enumerate_daemon_pids || return 1
        [ -z "$ENUMERATED_PIDS" ] && return 0
        sleep 1
        waited=$((waited + 1))
    done
    enumerate_daemon_pids || return 1
    for pid in $ENUMERATED_PIDS; do
        kill -KILL "$pid" 2>/dev/null || true
    done
    sleep 1
    enumerate_daemon_pids || return 1
    [ -z "$ENUMERATED_PIDS" ]
}

cleanup() {
    local status=$?
    local enum_ok=1
    local pid
    trap - EXIT INT TERM
    if ! enumerate_daemon_pids; then
        enum_ok=0
    fi
    if [ "$enum_ok" -eq 1 ] && [ -n "$ENUMERATED_PIDS" ]; then
        stop_setup_daemon >/dev/null 2>&1 || true
        force_stop_setup_daemon >/dev/null 2>&1 || true
        if ! enumerate_daemon_pids; then
            enum_ok=0
        fi
    fi
    # Never delete the work directory while the process state is unknown: a live
    # daemon could still own its home, and we cannot prove otherwise.
    if [ "$enum_ok" -eq 0 ]; then
        printf '[%s] cleanup: process state UNKNOWN (ps unavailable or unreadable); keeping workdir=%s; cannot confirm whether a daemon remains\n' \
            "$(timestamp_utc)" "$WORK" >&2
        return "$status"
    fi
    if [ -n "$ENUMERATED_PIDS" ]; then
        printf '[%s] cleanup: daemon survived force-stop; keeping workdir=%s\n' \
            "$(timestamp_utc)" "$WORK" >&2
        for pid in $ENUMERATED_PIDS; do
            printf '[%s] cleanup: orphan pid=%s; remediation: kill -TERM %s\n' \
                "$(timestamp_utc)" "$pid" "$pid" >&2
        done
        return "$status"
    fi
    if [ "$KEEP" -eq 1 ]; then
        printf '[%s] kept workdir=%s\n' "$(timestamp_utc)" "$WORK"
    else
        rm -rf "$WORK"
    fi
    return "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

evidence "harness=$HARNESS" "phase=binaries" "result=PASS" \
    "emo=$EMO_BIN" "mcp=$MCP_BIN" "daemon=$DAEMON_BIN"

# --- run setup in the isolated home ----------------------------------------

setup_rc=0
setup_out=$(run_tool EMO_MCP_BIN="$MCP_BIN" "$EMO_BIN" --home "$EMO_HOME" setup \
    2>"$DIAG/setup.err") || setup_rc=$?
if [ "$setup_rc" -ne 0 ]; then
    sed -n '1,120p' "$DIAG/setup.err" >&2 || true
    die "$EXIT_SETUP" "phase=setup result=FAIL: emo setup exited $setup_rc"
fi
printf '%s\n' "$setup_out" | grep -q -F 'daemon ready at' ||
    die "$EXIT_SETUP" "phase=setup result=FAIL: ordinary setup did not report readiness"
[ -S "$EMO_HOME/run/emo.sock" ] ||
    die "$EXIT_SETUP" "phase=setup result=FAIL: emo setup did not leave a running daemon"

doctor_out=$(run_tool "$EMO_BIN" --home "$EMO_HOME" doctor 2>"$DIAG/doctor.err") ||
    die "$EXIT_SETUP" "phase=doctor result=FAIL: emo doctor failed"
printf '%s' "$doctor_out" | grep -q -F "no message persistence: PASS" ||
    die "$EXIT_SETUP" "phase=doctor result=FAIL: no-message-persistence check did not pass"
evidence "harness=$HARNESS" "phase=setup" "result=PASS" "home=$EMO_HOME"

# --- validate the generated config and derive the MCP command --------------

CONFIG=""
SKILL=""
CONFIG_MCP=""
CONFIG_HOME=""

case "$HARNESS" in
    claude-code)
        CONFIG="$HOME_DIR/.claude.json"
        SKILL="$HOME_DIR/.claude/skills/emo/SKILL.md"
        [ -f "$CONFIG" ] || die "$EXIT_SCHEMA" "phase=config result=FAIL: $CONFIG was not written"
        [ "$(file_mode "$CONFIG")" = 600 ] ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: $CONFIG mode is not 0600"
        jq -e --arg command "$MCP_BIN" --arg home "$EMO_HOME" '
            (.mcpServers | type) == "object" and
            (.mcpServers.emo | type) == "object" and
            (.mcpServers.emo.type == "stdio") and
            (.mcpServers.emo.command == $command) and
            (.mcpServers.emo.args == []) and
            (.mcpServers.emo.env | type) == "object" and
            (.mcpServers.emo.env.EMO_HOME == $home) and
            ((.mcpServers.emo | keys) | sort) == ["args", "command", "env", "type"] and
            ((.mcpServers.emo.env | keys) | sort) == ["EMO_HOME"]
        ' "$CONFIG" >/dev/null ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: Claude Code JSON did not match the expected schema"
        CONFIG_MCP=$(jq -r '.mcpServers.emo.command' "$CONFIG")
        CONFIG_HOME=$(jq -r '.mcpServers.emo.env.EMO_HOME' "$CONFIG")
        [ -f "$SKILL" ] || die "$EXIT_SCHEMA" "phase=config result=FAIL: skill $SKILL was not written"
        grep -q -F "read_messages" "$SKILL" ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: skill does not describe read_messages"
        ;;
    codex)
        CONFIG="$HOME_DIR/.codex/config.toml"
        SKILL="$HOME_DIR/.codex/skills/emo/SKILL.md"
        [ -f "$CONFIG" ] || die "$EXIT_SCHEMA" "phase=config result=FAIL: $CONFIG was not written"
        [ "$(file_mode "$CONFIG")" = 600 ] ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: $CONFIG mode is not 0600"
        CONFIG_MCP=$(python3 - "$CONFIG" "$MCP_BIN" "$EMO_HOME" <<'PY'
import sys
import tomllib

path, command, home = sys.argv[1:4]
with open(path, "rb") as handle:
    data = tomllib.load(handle)
emo = data.get("mcp_servers", {}).get("emo")
assert isinstance(emo, dict), "mcp_servers.emo table is missing"
assert set(emo) == {"command", "args", "env"}, f"unexpected keys: {sorted(emo)}"
assert emo["command"] == command, "emo command does not match emo-mcp"
assert emo["args"] == [], "emo args must be empty"
assert emo["env"] == {"EMO_HOME": home}, "emo env must contain only EMO_HOME"
print(emo["command"])
PY
        ) || die "$EXIT_SCHEMA" "phase=config result=FAIL: Codex TOML did not match the expected schema"
        CONFIG_HOME="$EMO_HOME"
        [ -f "$SKILL" ] || die "$EXIT_SCHEMA" "phase=config result=FAIL: skill $SKILL was not written"
        grep -q -F "read_messages" "$SKILL" ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: skill does not describe read_messages"
        ;;
    generic)
        [ ! -e "$HOME_DIR/.claude.json" ] ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: generic run wrote a guessed Claude config"
        [ ! -e "$HOME_DIR/.codex/config.toml" ] ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: generic run wrote a guessed Codex config"
        [ -f "$EMO_HOME/GUIDE.md" ] ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: shared GUIDE.md was not written"
        printf '%s\n' "$setup_out" | grep -q -F "manual steps:" ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: setup did not print manual steps"
        printf '%s\n' "$setup_out" | grep -q -F "$MCP_BIN" ||
            die "$EXIT_SCHEMA" "phase=config result=FAIL: manual recipe does not name the emo-mcp path"
        CONFIG_MCP="$MCP_BIN"
        CONFIG_HOME="$EMO_HOME"
        ;;
esac

[ -x "$CONFIG_MCP" ] ||
    die "$EXIT_SCHEMA" "phase=config result=FAIL: configured MCP command is not executable: $CONFIG_MCP"
evidence "harness=$HARNESS" "phase=config-schema" "result=PASS" \
    "config=$CONFIG" "mcp_command=$CONFIG_MCP" "emo_home=$CONFIG_HOME"

# --- read the tool table through the configured MCP command ----------------

init_request='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"emo-verify","version":"1"}}}'
initialized_notification='{"jsonrpc":"2.0","method":"notifications/initialized"}'
list_request='{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'

mcp_rc=0
mcp_out=$(printf '%s\n%s\n%s\n' "$init_request" "$initialized_notification" "$list_request" |
    run_tool "EMO_HOME=$CONFIG_HOME" \
        "$CONFIG_MCP" 2>"$DIAG/mcp.err") || mcp_rc=$?
if [ "$mcp_rc" -ne 0 ]; then
    sed -n '1,120p' "$DIAG/mcp.err" >&2 || true
    die "$EXIT_MCP" "phase=mcp-tools result=FAIL: configured MCP command exited $mcp_rc"
fi

printf '%s\n' "$mcp_out" | jq -s -e '
    ([.[] | select(.id == 1)] | length) == 1 and
    ([.[] | select(.id == 1)][0].result |
        .serverInfo.name == "emo" and
        .capabilities.experimental["emo.desktopContract"].contract == "wechat_detection_only_v1") and
    ([.[] | select(.id == 2)] | length) == 1 and
    ([.[] | select(.id == 2)][0].result.tools as $tools
        | (["list_channels", "list_conversations", "read_messages", "send_message",
            "desktop_status", "list_desktop_conversations", "read_desktop_conversation"]
           - [$tools[].name] | length) == 0
          and ($tools | all((.name | type) == "string"
              and (.description | type) == "string"
              and (.inputSchema.type == "object")))
    )
' >/dev/null ||
    die "$EXIT_MCP" "phase=mcp-tools result=FAIL: emo MCP contract or tool table did not match the expected schema"

TOOLS=$(printf '%s\n' "$mcp_out" |
    jq -s -r '[.[] | select(.id == 2)][0].result.tools | map(.name) | join(",")')
evidence "harness=$HARNESS" "phase=mcp-tools" "result=PASS" "server=emo" \
    "desktop_contract=wechat_detection_only_v1" "tools=$TOOLS"

# --- stop the daemon -------------------------------------------------------

if ! stop_setup_daemon; then
    evidence "harness=$HARNESS" "phase=stop" "result=FAIL" "reasons=$STOP_FAILURES"
    printf '[%s] FAIL phase=stop: emo-daemon did not stop cleanly:%s\n' \
        "$(timestamp_utc)" "$STOP_FAILURES" >&2
    # The daemon was started by this run, so force-stop it before failing:
    # never leave an orphan whose home is about to be deleted. If the process
    # table is unreadable, kill nothing and keep the work directory.
    force_stop_setup_daemon || true
    if ! enumerate_daemon_pids; then
        die "$EXIT_STOP" "phase=stop result=FAIL:$STOP_FAILURES; process enumeration failed so cleanup cannot be confirmed; workdir kept at $WORK"
    fi
    if [ -n "$ENUMERATED_PIDS" ]; then
        for pid in $ENUMERATED_PIDS; do
            printf '[%s] phase=stop: daemon pid=%s still alive; remediation: kill -TERM %s\n' \
                "$(timestamp_utc)" "$pid" "$pid" >&2
        done
        die "$EXIT_STOP" "phase=stop result=FAIL:$STOP_FAILURES; process survived SIGKILL, workdir kept at $WORK"
    fi
    die "$EXIT_STOP" "phase=stop result=FAIL:$STOP_FAILURES (daemon process force-stopped cleanly; no orphan remains)"
fi
evidence "harness=$HARNESS" "phase=stop" "result=PASS"

printf '[%s] VERIFY PASS harness=%s config=%s tools=%s\n' \
    "$(timestamp_utc)" "$HARNESS" "$CONFIG" "$TOOLS"
