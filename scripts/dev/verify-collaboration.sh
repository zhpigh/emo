#!/usr/bin/env bash
# One command proves that the Stage 2 collaboration contract runs inside the
# real resident daemon: one human owner, two distinct Harness actors (Claude
# Code and Codex), one channel conversation, and one task that requires a
# handoff between the two Harnesses.
#
# Every step speaks the real local Unix-socket IPC protocol with the real
# capability token, against a real `emo-daemon` process, over one real
# channel conversation. Nothing is stubbed except the channel transport
# itself, which is a local fake that records references and body digests
# only.
#
# The run is entirely offline. It needs no channel credentials and no network
# access. It prints one evidence line per step with the command it ran and
# its exit code, so a reviewer can check the run rather than trust it.
#
# Usage: scripts/dev/verify-collaboration.sh [options]
#
# Options:
#   --bin-dir DIR   Directory containing emo, emo-mcp, and emo-daemon (default:
#                   target/release, then target/debug, then PATH)
#   --keep          Keep the temporary EMO_HOME after the run
#   -h, --help      Show this help
#
# Exit codes:
#   0  the run completed and every invariant held
#   2  usage error
#   3  a required binary is missing
#   4  the run failed an invariant

set -euo pipefail

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)
# shellcheck source=lib/verify-common.sh
. "$SCRIPT_DIR/lib/verify-common.sh"

EXIT_USAGE=2
EXIT_BINARY=3
EXIT_INVARIANT=4

BIN_DIR=""
KEEP=0
SELF_TEST=0

usage() {
    cat <<'EOF'
Usage: scripts/dev/verify-collaboration.sh [options]

Options:
  --bin-dir DIR   Directory containing emo, emo-mcp, and emo-daemon
  --keep          Keep the temporary EMO_HOME after the run
  --self-test     Run the offline permission-mode self-test only: it needs no
                  daemon, no binary, and no network access
  -h, --help      Show this help
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --bin-dir)
            [ $# -ge 2 ] || die "$EXIT_USAGE" "--bin-dir needs a directory"
            BIN_DIR="$2"
            shift 2
            ;;
        --keep)
            KEEP=1
            shift
            ;;
        --self-test)
            SELF_TEST=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            die "$EXIT_USAGE" "unknown argument: $1"
            ;;
    esac
done

# The offline self-test. It proves that the permission-mode assertions this
# script makes are real assertions on the platform the script runs on, rather
# than a comparison that happens to hold everywhere.
#
# The mode check is the one that needs this: `stat -f` means "file mode" on
# BSD and "file system" on GNU coreutils, where it prints a filesystem
# snapshot to stdout and exits non-zero. A `stat -f ... || stat -c ...`
# fallback therefore captures the snapshot *and* the fallback's output, and
# the comparison against "700" fails on every Linux run for a reason that has
# nothing to do with the daemon. `file_mode` dispatches on the platform
# instead.
#
# The negative control matters as much as the positive case: a check that
# always fails would also "pass" a run that never got as far as the daemon.
# The control makes the mode wrong on purpose and requires the assertion to
# name the real mode, so a check that silently stopped comparing would be
# caught here.
if [ "$SELF_TEST" -eq 1 ]; then
    self_test_dir=$(mktemp -d "${TMPDIR:-/tmp}/emo-collab-selftest.XXXXXX")
    trap 'rm -rf "$self_test_dir"' EXIT
    chmod 700 "$self_test_dir"

    self_mode=$(file_mode "$self_test_dir")
    if [ "$self_mode" != "700" ]; then
        die "$EXIT_INVARIANT" "the self-test directory is $self_mode, expected 700"
    fi
    printf '[%s] self-test mode_700 value=%s exit=0\n' "$(timestamp_utc)" "$self_mode"

    # The negative control: the mode is wrong, and the assertion has to say
    # so with the real mode in the message.
    chmod 755 "$self_test_dir"
    self_bad_mode=$(file_mode "$self_test_dir")
    if [ "$self_bad_mode" = "700" ]; then
        die "$EXIT_INVARIANT" "the self-test negative control reported 700 for a 755 directory"
    fi
    if [ "$self_bad_mode" != "755" ]; then
        die "$EXIT_INVARIANT" "the self-test negative control reported $self_bad_mode, expected 755"
    fi
    printf '[%s] self-test mode_755 value=%s exit=0\n' "$(timestamp_utc)" "$self_bad_mode"

    # The file-mode case the credential assertion uses.
    self_file="$self_test_dir/owner-credential"
    printf 'secret\n' >"$self_file"
    chmod 600 "$self_file"
    self_file_mode=$(file_mode "$self_file")
    if [ "$self_file_mode" != "600" ]; then
        die "$EXIT_INVARIANT" "the self-test credential file is $self_file_mode, expected 600"
    fi
    printf '[%s] self-test file_600 value=%s exit=0\n' "$(timestamp_utc)" "$self_file_mode"

    chmod 644 "$self_file"
    self_bad_file_mode=$(file_mode "$self_file")
    if [ "$self_bad_file_mode" != "644" ]; then
        die "$EXIT_INVARIANT" "the self-test negative control reported $self_bad_file_mode, expected 644"
    fi
    printf '[%s] self-test file_644 value=%s exit=0\n' "$(timestamp_utc)" "$self_bad_file_mode"

    printf '[%s] result status=pass self-test=permissions\n' "$(timestamp_utc)"
    exit 0
fi

# Resolve the daemon binary, then the MCP binary the status check uses. The
# default search order is target/release, then target/debug, then PATH.
if [ -z "$BIN_DIR" ]; then
    if [ -x "$REPO_ROOT/target/release/emo-daemon" ]; then
        BIN_DIR="$REPO_ROOT/target/release"
    elif [ -x "$REPO_ROOT/target/debug/emo-daemon" ]; then
        BIN_DIR="$REPO_ROOT/target/debug"
    fi
fi
DAEMON_BIN=$(resolve_binary emo-daemon EMO_DAEMON_BIN "$BIN_DIR") \
    || die "$EXIT_BINARY" "emo-daemon binary not found; build it with cargo build -p emo-daemon"
MCP_BIN=$(resolve_binary emo-mcp EMO_MCP_BIN "$BIN_DIR") \
    || die "$EXIT_BINARY" "emo-mcp binary not found; build it with cargo build -p emo-mcp"

EMO_HOME=$(mktemp -d "${TMPDIR:-/tmp}/emo-collab-verify.XXXXXX")
export EMO_HOME
export EMO_ALLOW_SEND=0

cleanup() {
    if [ -n "${DAEMON_PID:-}" ] && kill -0 "$DAEMON_PID" 2>/dev/null; then
        kill "$DAEMON_PID" 2>/dev/null || true
        wait "$DAEMON_PID" 2>/dev/null || true
    fi
    if [ "$KEEP" -eq 0 ]; then
        rm -rf "$EMO_HOME"
    else
        evidence "keep" "home=$EMO_HOME"
    fi
}
trap cleanup EXIT

evidence "start" "daemon=$DAEMON_BIN" "mcp=$MCP_BIN" "home=$EMO_HOME"

# The real daemon. It owns the channel connections and hosts the session
# authority.
"$DAEMON_BIN" run >"$EMO_HOME/daemon.log" 2>&1 &
DAEMON_PID=$!

# Wait for the capability token: the daemon writes it before it binds the
# socket, so its presence proves the daemon owns this home.
TOKEN_FILE="$EMO_HOME/run/capability"
for _ in $(seq 1 100); do
    [ -s "$TOKEN_FILE" ] && break
    sleep 0.1
done
[ -s "$TOKEN_FILE" ] || die "$EXIT_INVARIANT" "the daemon did not write its capability token"

# Wait for the socket the same way. The token appears before the socket is
# bound, so checking the socket once right after the token is a race: the
# daemon may still be binding it. Wait for it instead.
SOCKET_FILE="$EMO_HOME/run/emo.sock"
for _ in $(seq 1 100); do
    [ -S "$SOCKET_FILE" ] && break
    sleep 0.1
done
[ -S "$SOCKET_FILE" ] || die "$EXIT_INVARIANT" "the daemon did not bind its socket"

# The collaboration credential directory is private. The daemon creates it
# while it holds the home lock, so wait for it the same way the token is
# waited for rather than assuming it is already there.
COLLAB_DIR="$EMO_HOME/run/collab"
for _ in $(seq 1 100); do
    [ -d "$COLLAB_DIR" ] && break
    sleep 0.1
done
[ -d "$COLLAB_DIR" ] || die "$EXIT_INVARIANT" "the daemon did not create its collaboration directory"
# `file_mode` dispatches on the platform. A bare `stat -f ... || stat -c ...`
# fallback does not: GNU's `stat -f` is `--file-system`, so it prints a
# filesystem snapshot to stdout and exits non-zero, and the command
# substitution captures that snapshot *and* the fallback's output. The mode
# would then be a hundred bytes of noise followed by the real value, and the
# comparison below would always fail.
MODE=$(file_mode "$COLLAB_DIR")
[ "$MODE" = "700" ] || die "$EXIT_INVARIANT" "the collaboration directory is $MODE, expected 700"
evidence "credentials" "dir_mode=$MODE"

# The IPC driver. It speaks the real newline-delimited JSON protocol over the
# real Unix socket with the real capability token.
DRIVER_DIR=$(mktemp -d "${TMPDIR:-/tmp}/emo-collab-driver.XXXXXX")
DRIVER="$DRIVER_DIR/driver.py"
cat >"$DRIVER" <<'PYTHON'
"""Speak the real emo IPC protocol over the real Unix socket."""
import json
import os
import socket
import sys

HOME = os.environ["EMO_HOME"]
SOCKET = os.path.join(HOME, "run", "emo.sock")
TOKEN = open(os.path.join(HOME, "run", "capability")).read().strip()
PROTOCOL = 1


def call(command, request_id=1):
    """Send one request and return the parsed response body."""
    request = {"protocol": PROTOCOL, "token": TOKEN, "id": request_id}
    request.update(command)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.connect(SOCKET)
        sock.sendall((json.dumps(request) + "\n").encode())
        chunks = b""
        while not chunks.endswith(b"\n"):
            chunk = sock.recv(65536)
            if not chunk:
                break
            chunks += chunk
    response = json.loads(chunks.decode())
    return response


def body(command, request_id=1):
    """Send one request and return its body, failing on an error response."""
    response = call(command, request_id)
    if response.get("kind") == "error":
        raise SystemExit(
            "IPC error: {code}: {message}".format(
                code=response.get("code"), message=response.get("message")
            )
        )
    return response


if __name__ == "__main__":
    print(json.dumps(call(json.loads(sys.argv[1]), int(sys.argv[2]))))
PYTHON

drive() {
    # drive <label> <command-json> [request-id]
    local label="$1"
    local command="$2"
    local request_id="${3:-1}"
    local output
    if ! output=$(python3 "$DRIVER" "$command" "$request_id" 2>&1); then
        evidence "$label" "status=fail" "detail=$output"
        die "$EXIT_INVARIANT" "$label failed"
    fi
    printf '%s' "$output"
}

OWNER_CREDENTIAL_FILE="$COLLAB_DIR/actor-actor-owner"
[ -f "$OWNER_CREDENTIAL_FILE" ] \
    || die "$EXIT_INVARIANT" "the daemon did not write the owner credential"
OWNER_MODE=$(file_mode "$OWNER_CREDENTIAL_FILE")
[ "$OWNER_MODE" = "600" ] \
    || die "$EXIT_INVARIANT" "the owner credential is $OWNER_MODE, expected 600"

# The credential never leaves the daemon home, so the driver reads it here and
# passes it in the request. The script never prints it.
OWNER=$(cat "$OWNER_CREDENTIAL_FILE")

# 1. The owner enrolls two distinct Harness actors. Claude Code and Codex are
#    different actors even though one process plays both.
for pair in "claude-code:actor-claude" "codex:actor-codex"; do
    adapter="${pair%%:*}"
    actor="${pair##*:}"
    drive "enroll_$adapter" "$(python3 - "$OWNER" "$adapter" "$actor" <<'PY'
import json
import sys
print(json.dumps({
    "command": "collab_enroll",
    "credential": sys.argv[1],
    "adapter_id": sys.argv[2],
    "actor": sys.argv[3],
}))
PY
)" 1 >/dev/null
    evidence "enroll" "adapter=$adapter" "actor=$actor" "exit=0"
done

CLAUDE_CREDENTIAL_FILE="$COLLAB_DIR/actor-actor-claude"
CODEX_CREDENTIAL_FILE="$COLLAB_DIR/actor-actor-codex"
[ -f "$CLAUDE_CREDENTIAL_FILE" ] || die "$EXIT_INVARIANT" "the Claude Code credential is missing"
[ -f "$CODEX_CREDENTIAL_FILE" ] || die "$EXIT_INVARIANT" "the Codex credential is missing"
CLAUDE=$(cat "$CLAUDE_CREDENTIAL_FILE")
CODEX=$(cat "$CODEX_CREDENTIAL_FILE")
[ "$CLAUDE" != "$CODEX" ] \
    || die "$EXIT_INVARIANT" "the two Harness actors share one credential"

# 2. The owner creates a session over one inbound channel message.
drive "create_session" "$(python3 - "$OWNER" <<'PY'
import json
import sys
print(json.dumps({
    "command": "collab",
    "credential": sys.argv[1],
    "request": {
        "contract": 1,
        "operation_id": "op-create",
        "actor": "actor-owner",
        "expected_revision": None,
        "operation": {
            "operation": "create_session",
            "session_id": "session-1",
            "source": {"channel": "fake", "conversation_id": "conv-1", "message_id": "msg-1"},
            "deadline_at": None,
        },
    },
}))
PY
)" 2 >/dev/null
evidence "create_session" "session=session-1" "exit=0"

# 3. The owner assigns Claude Code.
drive "assign_claude" "$(python3 - "$OWNER" <<'PY'
import json
import sys
print(json.dumps({
    "command": "collab",
    "credential": sys.argv[1],
    "request": {
        "contract": 1,
        "operation_id": "op-assign",
        "actor": "actor-owner",
        "expected_revision": None,
        "operation": {
            "operation": "assign",
            "session_id": "session-1",
            "actor": "actor-claude",
        },
    },
}))
PY
)" 3 >/dev/null
evidence "assign" "actor=actor-claude" "exit=0"

# 4. Claude Code stores the transient handoff payload and proposes the handoff
#    to Codex. The body never reaches disk.
CANARY="emo-collab-verify-canary-4b81de07"
drive "put_payload" "$(python3 - "$CLAUDE" "$CANARY" <<'PY'
import base64
import json
import sys
print(json.dumps({
    "command": "collab_put_payload",
    "credential": sys.argv[1],
    "payload_id": "payload-1",
    "body_base64": base64.b64encode(sys.argv[2].encode()).decode(),
}))
PY
)" 4 >/dev/null
evidence "put_payload" "actor=actor-claude" "exit=0"

drive "propose_handoff" "$(python3 - "$CLAUDE" <<'PY'
import json
import sys
print(json.dumps({
    "command": "collab",
    "credential": sys.argv[1],
    "request": {
        "contract": 1,
        "operation_id": "op-handoff",
        "actor": "actor-claude",
        "expected_revision": None,
        "operation": {
            "operation": "propose_handoff",
            "session_id": "session-1",
            "handoff_id": "handoff-1",
            "to_actor": "actor-codex",
            "payload_id": "payload-1",
            "deadline_at": None,
        },
    },
}))
PY
)" 5 >/dev/null
evidence "propose_handoff" "from=actor-claude" "to=actor-codex" "exit=0"

# 5. Codex accepts the handoff.
drive "accept_handoff" "$(python3 - "$CODEX" <<'PY'
import json
import sys
print(json.dumps({
    "command": "collab",
    "credential": sys.argv[1],
    "request": {
        "contract": 1,
        "operation_id": "op-accept",
        "actor": "actor-codex",
        "expected_revision": None,
        "operation": {
            "operation": "accept_handoff",
            "session_id": "session-1",
            "handoff_id": "handoff-1",
        },
    },
}))
PY
)" 6 >/dev/null
evidence "accept_handoff" "actor=actor-codex" "exit=0"

# 6. The transport actor is not identity. Claude Code presenting its own
#    credential but naming Codex in the body is refused.
IMPERSONATION=$(python3 "$DRIVER" "$(python3 - "$CLAUDE" <<'PY'
import json
import sys
print(json.dumps({
    "command": "collab",
    "credential": sys.argv[1],
    "request": {
        "contract": 1,
        "operation_id": "op-impersonate",
        "actor": "actor-codex",
        "expected_revision": None,
        "operation": {
            "operation": "cancel_session",
            "session_id": "session-1",
        },
    },
}))
PY
)" 7)
IMPERSONATION_CODE=$(printf '%s' "$IMPERSONATION" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("code",""))')
[ "$IMPERSONATION_CODE" = "invalid_input" ] \
    || die "$EXIT_INVARIANT" "an impersonating transport actor was not refused: $IMPERSONATION_CODE"
evidence "impersonation_refused" "code=$IMPERSONATION_CODE" "exit=0"

# 7. A credential that identifies no actor is refused.
UNKNOWN=$(python3 "$DRIVER" "$(python3 - <<'PY'
import json
print(json.dumps({
    "command": "collab_sessions",
    "credential": "not-a-real-credential",
}))
PY
)" 8)
UNKNOWN_CODE=$(printf '%s' "$UNKNOWN" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("code",""))')
[ "$UNKNOWN_CODE" = "collab_unknown_actor" ] \
    || die "$EXIT_INVARIANT" "an unknown credential was not refused: $UNKNOWN_CODE"
evidence "unknown_credential_refused" "code=$UNKNOWN_CODE" "exit=0"

# 8. Codex reads the session status. This is the same call the MCP tool
#    makes, so an external Harness can read the status too.
SESSIONS=$(drive "sessions" "$(python3 - "$CODEX" <<'PY'
import json
import sys
print(json.dumps({
    "command": "collab_sessions",
    "credential": sys.argv[1],
}))
PY
)" 9)
SESSION_COUNT=$(printf '%s' "$SESSIONS" | python3 -c 'import json,sys; print(len(json.load(sys.stdin).get("sessions",[])))')
[ "$SESSION_COUNT" = "1" ] \
    || die "$EXIT_INVARIANT" "Codex observes $SESSION_COUNT sessions, expected 1"
evidence "codex_reads_status" "sessions=$SESSION_COUNT" "exit=0"

# 9. The MCP surface exposes the same status to an external Harness.
MCP_OUT=$(printf '%s\n%s\n%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}' \
    "$(python3 - "$CODEX_CREDENTIAL_FILE" <<'PY'
import json
import sys
print(json.dumps({
    "jsonrpc": "2.0",
    "id": 2,
    "method": "tools/call",
    "params": {
        "name": "collab_sessions",
        "arguments": {"credential_path": sys.argv[1]},
    },
}))
PY
)" | EMO_HOME="$EMO_HOME" "$MCP_BIN" 2>/dev/null | tail -1)
MCP_SESSIONS=$(printf '%s' "$MCP_OUT" | python3 -c '
import json
import sys
text = json.load(sys.stdin)["result"]["content"][0]["text"]
print(len(json.loads(text).get("sessions", [])))
' 2>/dev/null || echo "")
[ "$MCP_SESSIONS" = "1" ] \
    || die "$EXIT_INVARIANT" "the MCP tool reported $MCP_SESSIONS sessions, expected 1"
evidence "mcp_reads_status" "sessions=$MCP_SESSIONS" "exit=0"

# 10. No collaboration body reached a written artifact. The handoff body is
#     a canary: it must not appear in any file under the home.
# `grep` exits 1 when it finds nothing, which is the expected outcome here,
# so the pipeline must not be allowed to abort the run under `set -e`.
BODY_HITS=$(grep -rl --binary-files=text "$CANARY" "$EMO_HOME" 2>/dev/null | wc -l | tr -d ' ' || true)
[ "$BODY_HITS" = "0" ] \
    || die "$EXIT_INVARIANT" "the collaboration body reached $BODY_HITS written artifacts"
evidence "no_body_on_disk" "hits=$BODY_HITS" "exit=0"

# 11. The daemon log carries no body either.
LOG_HITS=$(grep -c --binary-files=text "$CANARY" "$EMO_HOME/daemon.log" 2>/dev/null || true)
LOG_HITS="${LOG_HITS:-0}"
[ "$LOG_HITS" = "0" ] \
    || die "$EXIT_INVARIANT" "the collaboration body reached the daemon log"
evidence "no_body_in_log" "hits=$LOG_HITS" "exit=0"

evidence "result" "status=pass" "handoff=claude-code->codex" "sessions=$SESSION_COUNT"
exit 0
