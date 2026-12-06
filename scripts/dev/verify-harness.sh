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
EXIT_SETUP=4
EXIT_SCHEMA=5
EXIT_MCP=6
EXIT_STOP=7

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
`emo setup` with every channel credential variable removed from the child
environment. It validates the generated config strictly, launches the command
named in that config over stdio MCP, and requires the emo tool table.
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
mkdir -p "$HOME_DIR" "$EMO_HOME" "$DIAG"

case "$HARNESS" in
    claude-code) mkdir -p "$HOME_DIR/.claude" ;;
    codex) mkdir -p "$HOME_DIR/.codex" ;;
    generic) ;;
esac

# Every child that might start or probe the daemon runs with channel and
# Harness override variables removed. This keeps the verification hermetic.
HERMETIC_VARS="EMO_FEISHU_APP_ID EMO_FEISHU_APP_SECRET EMO_FEISHU_BOT_OPEN_ID EMO_FEISHU_DOMAIN EMO_DINGTALK_CLIENT_ID EMO_DINGTALK_CLIENT_SECRET EMO_DINGTALK_ROBOT_CODE EMO_DINGTALK_API_BASE EMO_QQ_APP_ID EMO_QQ_CLIENT_SECRET EMO_QQ_API_BASE EMO_QQ_TOKEN_URL EMO_WECOM_BOT_ID EMO_WECOM_BOT_SECRET EMO_WECOM_WS_URL EMO_WECHAT_DESKTOP EMO_WECHAT_DESKTOP_APP_PATH EMO_WECHAT_DESKTOP_ALLOWED_TARGETS EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX EMO_WECHAT_DESKTOP_POLL_MS EMO_ALLOW_SEND EMO_ALLOWED_CHANNELS EMO_ALLOWED_CONVERSATIONS CLAUDE_CONFIG_DIR CODEX_HOME"
hermetic=(env)
for name in $HERMETIC_VARS; do
    hermetic+=(-u "$name")
done

# Harness detection must come only from the seeded directory, never from a
# binary that happens to be on the operator's PATH. The empty directory is a
# valid PATH with no executables in it.
CHILD_PATH="$WORK/empty-bin"
mkdir -p "$CHILD_PATH"

run_tool() {
    "${hermetic[@]}" HOME="$HOME_DIR" PATH="$CHILD_PATH" EMO_HOME="$EMO_HOME" \
        EMO_DAEMON_BIN="$DAEMON_BIN" "$@"
}

stop_setup_daemon() {
    local waited=0
    run_tool "$DAEMON_BIN" stop --home "$EMO_HOME" >"$DIAG/stop.out" 2>"$DIAG/stop.err" || true
    while [ -S "$EMO_HOME/run/emo.sock" ] && [ "$waited" -lt 20 ]; do
        waited=$((waited + 1))
        sleep 1
    done
    [ ! -S "$EMO_HOME/run/emo.sock" ]
}

cleanup() {
    local status=$?
    trap - EXIT INT TERM
    if [ -S "$EMO_HOME/run/emo.sock" ]; then
        stop_setup_daemon || true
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
    "${hermetic[@]}" HOME="$HOME_DIR" PATH="$CHILD_PATH" EMO_HOME="$CONFIG_HOME" \
        EMO_DAEMON_BIN="$DAEMON_BIN" "$CONFIG_MCP" 2>"$DIAG/mcp.err") || mcp_rc=$?
if [ "$mcp_rc" -ne 0 ]; then
    sed -n '1,120p' "$DIAG/mcp.err" >&2 || true
    die "$EXIT_MCP" "phase=mcp-tools result=FAIL: configured MCP command exited $mcp_rc"
fi

printf '%s\n' "$mcp_out" | jq -s -e '
    ([.[] | select(.id == 1)] | length) == 1 and
    ([.[] | select(.id == 1)][0].result.serverInfo.name == "emo") and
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
    die "$EXIT_MCP" "phase=mcp-tools result=FAIL: emo MCP tool table did not match the expected schema"

TOOLS=$(printf '%s\n' "$mcp_out" |
    jq -s -r '[.[] | select(.id == 2)][0].result.tools | map(.name) | join(",")')
evidence "harness=$HARNESS" "phase=mcp-tools" "result=PASS" "server=emo" "tools=$TOOLS"

# --- stop the daemon -------------------------------------------------------

stop_setup_daemon || die "$EXIT_STOP" "phase=stop result=FAIL: emo-daemon did not stop cleanly"
evidence "harness=$HARNESS" "phase=stop" "result=PASS"

printf '[%s] VERIFY PASS harness=%s config=%s tools=%s\n' \
    "$(timestamp_utc)" "$HARNESS" "$CONFIG" "$TOOLS"
