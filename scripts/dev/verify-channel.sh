#!/usr/bin/env bash
# One command proves send -> receive -> reply -> no message body on disk for a
# single channel. See scripts/dev/README.md for the channel/credential matrix.
set -euo pipefail

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
# shellcheck source=lib/verify-common.sh
. "$SCRIPT_DIR/lib/verify-common.sh"

SCRIPT_PATH="$SCRIPT_DIR/$(basename -- "$0")"

EXIT_USAGE=2
EXIT_CREDENTIALS=3
EXIT_DAEMON=4
EXIT_RECEIVE=5
EXIT_SEND=6
EXIT_LEAK=7
EXIT_DRIFT=8
EXIT_STOP=9

usage() {
    cat <<'EOF'
Usage: scripts/dev/verify-channel.sh <channel> [options]

Channels: mock, feishu, dingtalk, qq, wecom, wechat

Options:
  --bin-dir DIR        Directory containing emo and emo-daemon (default:
                       target/release, then target/debug, then PATH)
  --target ID          Conversation that receives the marker and the reply
                       (or set EMO_VERIFY_TARGET)
  --timeout SECONDS    Seconds to wait for the inbound marker (default 300)
  --non-interactive    Fail instead of waiting for an operator to send
  --keep               Keep the temporary home and logs after the run
  --list               Print the channel/credential matrix
  --self-test          Run the offline happy path and the negative control
  --negative-control   Internal: make the mock fixture leak the marker on disk
  -h, --help           Show this help

The inbound marker must be sent by a real account. emo uses official outbound
APIs only, so this command cannot impersonate a user. Set
EMO_VERIFY_PEER_SEND_CMD to a shell command that sends the marker as that
account (the marker, target, and channel arrive in EMO_VERIFY_PEER_MARKER,
EMO_VERIFY_PEER_TARGET, and EMO_VERIFY_CHANNEL); otherwise the command prints
the marker and waits for you to send it from the real account.

The reply is sent by the daemon through the official API. Credential values are
never printed or written to any file.
EOF
}

list_matrix() {
    cat <<'EOF'
channel    required environment variables                              target format
mock       none (offline fixture)                                      ignored
feishu     EMO_FEISHU_APP_ID EMO_FEISHU_APP_SECRET                     chat id (oc_...)
dingtalk   EMO_DINGTALK_CLIENT_ID EMO_DINGTALK_CLIENT_SECRET           user:<staff_id> or group:<open_conversation_id>
qq         EMO_QQ_APP_ID EMO_QQ_CLIENT_SECRET                          user:<user_openid> or group:<group_openid>
wecom      EMO_WECOM_BOT_ID EMO_WECOM_BOT_SECRET                       user:<userid> or group:<chatid>
wechat     EMO_WECHAT_DESKTOP=1 EMO_WECHAT_DESKTOP_ALLOWED_TARGETS     target id from emo desktop-conversations

Recommended: EMO_FEISHU_BOT_OPEN_ID. Optional overrides:
EMO_DINGTALK_ROBOT_CODE, EMO_QQ_API_BASE, EMO_QQ_TOKEN_URL,
EMO_WECOM_WS_URL, EMO_WECHAT_DESKTOP_APP_PATH,
EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX, EMO_WECHAT_DESKTOP_POLL_MS.
EOF
}

channel_required_vars() {
    case "$1" in
        mock) ;;
        feishu) printf '%s\n' "EMO_FEISHU_APP_ID EMO_FEISHU_APP_SECRET" ;;
        dingtalk) printf '%s\n' "EMO_DINGTALK_CLIENT_ID EMO_DINGTALK_CLIENT_SECRET" ;;
        qq) printf '%s\n' "EMO_QQ_APP_ID EMO_QQ_CLIENT_SECRET" ;;
        wecom) printf '%s\n' "EMO_WECOM_BOT_ID EMO_WECOM_BOT_SECRET" ;;
        wechat) printf '%s\n' "EMO_WECHAT_DESKTOP EMO_WECHAT_DESKTOP_ALLOWED_TARGETS" ;;
        *) return 1 ;;
    esac
}

MODE=run
NEGATIVE_CONTROL=0
CHANNEL=""
BIN_DIR="${EMO_BIN_DIR:-}"
TARGET="${EMO_VERIFY_TARGET:-}"
INBOUND_TIMEOUT="${EMO_VERIFY_TIMEOUT:-300}"
CONNECT_TIMEOUT="${EMO_VERIFY_CONNECT_TIMEOUT:-60}"
KEEP=0
NON_INTERACTIVE=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --bin-dir)
            [ "$#" -ge 2 ] || die "$EXIT_USAGE" "--bin-dir needs a value"
            BIN_DIR="$2"
            shift 2
            ;;
        --target)
            [ "$#" -ge 2 ] || die "$EXIT_USAGE" "--target needs a value"
            TARGET="$2"
            shift 2
            ;;
        --timeout)
            [ "$#" -ge 2 ] || die "$EXIT_USAGE" "--timeout needs a value"
            INBOUND_TIMEOUT="$2"
            shift 2
            ;;
        --non-interactive) NON_INTERACTIVE=1; shift ;;
        --keep) KEEP=1; shift ;;
        --list) list_matrix; exit 0 ;;
        --self-test) MODE=self-test; shift ;;
        --negative-control) NEGATIVE_CONTROL=1; shift ;;
        -h|--help) usage; exit 0 ;;
        -*) die "$EXIT_USAGE" "unknown option: $1" ;;
        *)
            if [ -n "$CHANNEL" ]; then
                die "$EXIT_USAGE" "only one channel may be given"
            fi
            CHANNEL="$1"
            shift
            ;;
    esac
done

case "$INBOUND_TIMEOUT" in
    ''|*[!0-9]*) die "$EXIT_USAGE" "--timeout must be a non-negative integer" ;;
esac
case "$CONNECT_TIMEOUT" in
    ''|*[!0-9]*) die "$EXIT_USAGE" "EMO_VERIFY_CONNECT_TIMEOUT must be a non-negative integer" ;;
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

EMO_CLI=""
FIXTURE_CLI=""
DAEMON_CLI=""
WORK=""
FAKE_HOME=""
EMO_HOME=""
LOGS=""
DIAG=""
DAEMON_PID=""
DOCTOR_OUT=""
INBOUND_MARKER=""
REPLY_MARKER=""
INBOUND_MESSAGE_ID=""
SCAN_FILES_THIS_PASS=0

cleanup() {
    local status=$?
    trap - EXIT INT TERM
    if [ -n "${DAEMON_PID:-}" ] && kill -0 "$DAEMON_PID" 2>/dev/null; then
        kill -TERM "$DAEMON_PID" 2>/dev/null || true
        sleep 1
        kill -KILL "$DAEMON_PID" 2>/dev/null || true
        wait "$DAEMON_PID" 2>/dev/null || true
    fi
    if [ -n "${WORK:-}" ] && [ -d "$WORK" ]; then
        if [ "$KEEP" -eq 1 ]; then
            printf '[%s] kept workdir=%s\n' "$(timestamp_utc)" "$WORK"
        else
            rm -rf "$WORK"
        fi
    fi
    return "$status"
}

run_selftest() {
    local emo fixture
    emo=$(resolve_binary emo EMO_BIN "$BIN_DIR") ||
        die "$EXIT_USAGE" "emo binary not found; build with cargo build --workspace or set EMO_BIN/--bin-dir"
    emo=$(absolute_path "$emo")
    fixture=$(resolve_binary emo-verify-fixture EMO_VERIFY_FIXTURE_BIN "$BIN_DIR") ||
        die "$EXIT_USAGE" "emo-verify-fixture not found; build with: cargo build -p emo-testkit --bin emo-verify-fixture"
    fixture=$(absolute_path "$fixture")

    mkdir -p "$WORK/selftest"
    local happy_log="$WORK/selftest/happy.log"
    local negative_log="$WORK/selftest/negative.log"
    local happy_rc=0
    local negative_rc=0

    if env -u EMO_VERIFY_NEGATIVE_CONTROL -u EMO_VERIFY_LEAK_PATH -u EMO_VERIFY_TARGET \
        -u EMO_BIN_DIR EMO_BIN="$emo" EMO_VERIFY_FIXTURE_BIN="$fixture" \
        "$SCRIPT_PATH" mock --bin-dir "$BIN_DIR" --timeout 30 \
        >"$happy_log" 2>&1; then
        happy_rc=0
    else
        happy_rc=$?
    fi

    if env -u EMO_VERIFY_NEGATIVE_CONTROL -u EMO_VERIFY_LEAK_PATH -u EMO_VERIFY_TARGET \
        -u EMO_BIN_DIR EMO_BIN="$emo" EMO_VERIFY_FIXTURE_BIN="$fixture" \
        "$SCRIPT_PATH" mock --bin-dir "$BIN_DIR" --timeout 30 --negative-control \
        >"$negative_log" 2>&1; then
        negative_rc=0
    else
        negative_rc=$?
    fi

    if [ "$happy_rc" -ne 0 ]; then
        sed -n '1,200p' "$happy_log" >&2
        die "$EXIT_DRIFT" "self-test happy path failed with exit $happy_rc"
    fi
    grep -q -F "VERIFY PASS channel=mock" "$happy_log" || {
        sed -n '1,200p' "$happy_log" >&2
        die "$EXIT_DRIFT" "self-test happy path did not print VERIFY PASS"
    }
    if [ "$negative_rc" -ne "$EXIT_LEAK" ]; then
        sed -n '1,200p' "$negative_log" >&2
        die "$EXIT_DRIFT" "self-test negative control must exit $EXIT_LEAK, got $negative_rc"
    fi
    grep -q -F "落盘检查 FAIL" "$negative_log" || {
        sed -n '1,200p' "$negative_log" >&2
        die "$EXIT_DRIFT" "self-test negative control did not fail at the leak scan"
    }
    grep -q -F "leak-canary.log" "$negative_log" || {
        sed -n '1,200p' "$negative_log" >&2
        die "$EXIT_DRIFT" "self-test negative control did not name the planted leak path"
    }

    evidence "suite=selftest" "case=happy-path" "result=PASS" "exit=0"
    evidence "suite=selftest" "case=negative-control" "result=PASS" "exit=$EXIT_LEAK" "leak=detected"
    printf '[%s] SELFTEST PASS\n' "$(timestamp_utc)"
}

run_doctor() {
    HOME="$FAKE_HOME" EMO_HOME="$EMO_HOME" "$EMO_CLI" --home "$EMO_HOME" doctor
}

run_scans() {
    local files=0
    scan_tree "$FAKE_HOME" "$INBOUND_MARKER" "$REPLY_MARKER"
    files=$((files + SCAN_FILE_COUNT))
    add_scan_results
    scan_tree "$DIAG" "$INBOUND_MARKER" "$REPLY_MARKER"
    files=$((files + SCAN_FILE_COUNT))
    add_scan_results
    scan_text "diagnostics:emo-doctor" "$DOCTOR_OUT" "$INBOUND_MARKER" "$REPLY_MARKER"
    add_scan_results
    SCAN_FILES_THIS_PASS="$files"
}

wait_for_daemon() {
    local deadline=$(( $(date +%s) + CONNECT_TIMEOUT ))
    local out
    while [ "$(date +%s)" -le "$deadline" ]; do
        if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
            return 1
        fi
        if [ -S "$EMO_HOME/run/emo.sock" ] && [ -f "$EMO_HOME/run/capability" ]; then
            if out=$(run_doctor 2>"$DIAG/doctor.err"); then
                DOCTOR_OUT="$out"
                return 0
            fi
        fi
        sleep 1
    done
    return 1
}

wait_for_connected() {
    local deadline=$(( $(date +%s) + CONNECT_TIMEOUT ))
    local out
    while [ "$(date +%s)" -le "$deadline" ]; do
        if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
            return 1
        fi
        if out=$(run_doctor 2>"$DIAG/doctor.err"); then
            DOCTOR_OUT="$out"
            if printf '%s' "$out" | grep -Eq "^[[:space:]]+${CHANNEL_ID}:[[:space:]]+connected=true"; then
                return 0
            fi
        fi
        sleep 1
    done
    return 1
}

wait_for_inbound() {
    local deadline=$(( $(date +%s) + INBOUND_TIMEOUT ))
    local json=""
    local message_id=""
    while [ "$(date +%s)" -le "$deadline" ]; do
        if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
            return 2
        fi
        if json=$(HOME="$FAKE_HOME" EMO_HOME="$EMO_HOME" "$EMO_CLI" --home "$EMO_HOME" \
            recv --conversation "$TARGET" --limit 100 --json 2>"$DIAG/recv.err"); then
            message_id=$(printf '%s\n' "$json" |
                jq -r --arg marker "$INBOUND_MARKER" \
                    '.[] | select(.text != null and (.text | contains($marker))) | .envelope.message_id' 2>/dev/null |
                head -n 1 || true)
            if [ -n "$message_id" ]; then
                INBOUND_MESSAGE_ID="$message_id"
                return 0
            fi
        fi
        sleep 1
    done
    return 1
}

stop_real_daemon() {
    local waited=0
    HOME="$FAKE_HOME" EMO_HOME="$EMO_HOME" "$DAEMON_CLI" \
        stop --home "$EMO_HOME" >/dev/null 2>"$DIAG/stop.err" || true
    while kill -0 "$DAEMON_PID" 2>/dev/null; do
        waited=$((waited + 1))
        if [ "$waited" -ge 15 ]; then
            stop_pid "$DAEMON_PID" 10 || true
            DAEMON_PID=""
            return 1
        fi
        sleep 1
    done
    wait "$DAEMON_PID" 2>/dev/null || true
    DAEMON_PID=""
    [ ! -S "$EMO_HOME/run/emo.sock" ] || return 1
    return 0
}

# --- dispatch before any credentials are read ------------------------------

WORK=$(mktemp -d "${TMPDIR:-/tmp}/emo-verify-channel.XXXXXX") ||
    die "$EXIT_USAGE" "could not create a temporary work directory"
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ "$MODE" = self-test ]; then
    run_selftest
    exit 0
fi

if [ -z "$CHANNEL" ]; then
    usage >&2
    die "$EXIT_USAGE" "missing channel"
fi
channel_required_vars "$CHANNEL" >/dev/null 2>&1 ||
    die "$EXIT_USAGE" "unknown channel: $CHANNEL (see --list)"
if [ "$NEGATIVE_CONTROL" -eq 1 ] && [ "$CHANNEL" != mock ]; then
    die "$EXIT_USAGE" "--negative-control is only valid with the mock channel"
fi

if [ "$CHANNEL" = mock ]; then
    CHANNEL_ID=fake
    TARGET="${TARGET:-verify-conversation}"
else
    CHANNEL_ID="$CHANNEL"
    [ -n "$TARGET" ] ||
        die "$EXIT_USAGE" "missing --target or EMO_VERIFY_TARGET for channel $CHANNEL"
fi

missing=""
for name in $(channel_required_vars "$CHANNEL"); do
    if ! var_nonempty "$name"; then
        missing="$missing $name"
    fi
done
if [ "$CHANNEL" = wechat ]; then
    [ "$(uname -s)" = Darwin ] ||
        die "$EXIT_CREDENTIALS" "phase=credentials result=FAIL: wechat desktop requires macOS"
    if [ "$(var_value EMO_WECHAT_DESKTOP)" != "1" ]; then
        missing="$missing EMO_WECHAT_DESKTOP=1"
    fi
fi
if [ -n "$missing" ]; then
    evidence "channel=$CHANNEL" "phase=credentials" "result=FAIL" "missing=\"$missing\""
    die "$EXIT_CREDENTIALS" "phase=credentials result=FAIL: set${missing} (values are never printed)"
fi
if [ "$CHANNEL" = wechat ]; then
    allowed=",$(var_value EMO_WECHAT_DESKTOP_ALLOWED_TARGETS),"
    case "$allowed" in
        *",$TARGET,"*) ;;
        *) die "$EXIT_CREDENTIALS" "phase=credentials result=FAIL: target is not in EMO_WECHAT_DESKTOP_ALLOWED_TARGETS" ;;
    esac
fi

EMO_CLI=$(resolve_binary emo EMO_BIN "$BIN_DIR") ||
    die "$EXIT_USAGE" "emo binary not found; build with cargo build --workspace or set EMO_BIN/--bin-dir"
EMO_CLI=$(absolute_path "$EMO_CLI")

if [ "$CHANNEL" = mock ]; then
    FIXTURE_CLI=$(resolve_binary emo-verify-fixture EMO_VERIFY_FIXTURE_BIN "$BIN_DIR") ||
        die "$EXIT_USAGE" "emo-verify-fixture not found; build with: cargo build -p emo-testkit --bin emo-verify-fixture"
    FIXTURE_CLI=$(absolute_path "$FIXTURE_CLI")
    export EMO_DAEMON_BIN="$WORK/absent-emo-daemon"
else
    DAEMON_CLI=$(resolve_binary emo-daemon EMO_DAEMON_BIN "$BIN_DIR") ||
        die "$EXIT_USAGE" "emo-daemon binary not found; build with cargo build --workspace or set EMO_DAEMON_BIN/--bin-dir"
    DAEMON_CLI=$(absolute_path "$DAEMON_CLI")
    export EMO_DAEMON_BIN="$DAEMON_CLI"
fi

FAKE_HOME="$WORK/home"
EMO_HOME="$FAKE_HOME/emo-home"
LOGS="$FAKE_HOME/logs"
DIAG="$WORK/diagnostics"
mkdir -p "$EMO_HOME" "$LOGS" "$DIAG" "$WORK/peer"

INBOUND_MARKER=$(make_marker in)
REPLY_MARKER=$(make_marker out)
start_scan_totals

evidence "channel=$CHANNEL" "phase=credentials" "result=PASS" \
    "required=\"$(channel_required_vars "$CHANNEL")\""

# --- start the daemon in an isolated home ----------------------------------

if [ "$CHANNEL" = mock ]; then
    export EMO_VERIFY_CONVERSATION="$TARGET"
    export EMO_VERIFY_INBOUND_MARKER="$INBOUND_MARKER"
    export EMO_VERIFY_INBOUND_MESSAGE_ID="verify-inbound-1"
    export EMO_VERIFY_EVIDENCE="$WORK/evidence.json"
    if [ "$NEGATIVE_CONTROL" -eq 1 ]; then
        export EMO_VERIFY_NEGATIVE_CONTROL=1
        export EMO_VERIFY_LEAK_PATH="$FAKE_HOME/leak-canary.log"
    fi
    credential_vars="EMO_FEISHU_APP_ID EMO_FEISHU_APP_SECRET EMO_FEISHU_BOT_OPEN_ID EMO_FEISHU_DOMAIN EMO_DINGTALK_CLIENT_ID EMO_DINGTALK_CLIENT_SECRET EMO_DINGTALK_ROBOT_CODE EMO_DINGTALK_API_BASE EMO_QQ_APP_ID EMO_QQ_CLIENT_SECRET EMO_QQ_API_BASE EMO_QQ_TOKEN_URL EMO_WECOM_BOT_ID EMO_WECOM_BOT_SECRET EMO_WECOM_WS_URL EMO_WECHAT_DESKTOP EMO_WECHAT_DESKTOP_APP_PATH EMO_WECHAT_DESKTOP_ALLOWED_TARGETS EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX EMO_WECHAT_DESKTOP_POLL_MS"
    unset_args=()
    for name in $credential_vars; do
        unset_args+=(-u "$name")
    done
    (
        export HOME="$FAKE_HOME"
        export EMO_HOME="$EMO_HOME"
        exec env "${unset_args[@]}" "$FIXTURE_CLI" --home "$EMO_HOME"
    ) >"$LOGS/fixture.log" 2>&1 &
    DAEMON_PID=$!
    evidence "channel=$CHANNEL" "phase=daemon-start" "mode=mock" "daemon=emo-verify-fixture" "home=$EMO_HOME"
else
    (
        export HOME="$FAKE_HOME"
        export EMO_HOME="$EMO_HOME"
        export EMO_ALLOW_SEND=1
        export EMO_ALLOWED_CHANNELS="$CHANNEL_ID"
        export EMO_ALLOWED_CONVERSATIONS="$TARGET"
        exec "$DAEMON_CLI" run --home "$EMO_HOME"
    ) >"$LOGS/daemon.log" 2>&1 &
    DAEMON_PID=$!
    evidence "channel=$CHANNEL" "phase=daemon-start" "mode=live" "daemon=emo-daemon" "home=$EMO_HOME"
fi

if ! wait_for_daemon; then
    die "$EXIT_DAEMON" "phase=daemon-start result=FAIL: daemon did not become usable (see $LOGS/daemon.log)"
fi
printf '%s' "$DOCTOR_OUT" | grep -q -F "no message persistence: PASS" ||
    die "$EXIT_DAEMON" "phase=daemon-start result=FAIL: emo doctor did not confirm no message persistence"
evidence "channel=$CHANNEL" "phase=daemon-start" "result=PASS" "socket=$EMO_HOME/run/emo.sock"

if ! wait_for_connected; then
    printf '%s\n' "$DOCTOR_OUT" | sed -n '/channels:/,$p' >&2 || true
    die "$EXIT_DAEMON" "phase=daemon-channel-connect channel=$CHANNEL_ID result=FAIL: channel did not report connected=true within ${CONNECT_TIMEOUT}s"
fi
evidence "channel=$CHANNEL" "phase=daemon-channel-connect" "result=PASS" "connected=true"

if [ "$CHANNEL" = wechat ]; then
    status_json=$(HOME="$FAKE_HOME" EMO_HOME="$EMO_HOME" "$EMO_CLI" --home "$EMO_HOME" \
        desktop-status --connector wechat 2>"$DIAG/desktop-status.err") ||
        die "$EXIT_DAEMON" "phase=desktop-readiness result=FAIL: emo desktop-status failed"
    desktop_state=$(printf '%s' "$status_json" | jq -r '.state // "unknown"')
    if [ "$desktop_state" != ready ]; then
        die "$EXIT_DAEMON" "phase=desktop-readiness result=FAIL: wechat state=$desktop_state (requires an unlocked isolated macOS session, Accessibility permission, and WeChat running)"
    fi
    evidence "channel=$CHANNEL" "phase=desktop-readiness" "result=PASS" "state=ready"
fi

# --- send the inbound marker (real account) and confirm the daemon saw it ---

if [ "$CHANNEL" = mock ]; then
    evidence "channel=$CHANNEL" "phase=send-marker" "result=PASS" \
        "marker=$INBOUND_MARKER" "source=fixture"
else
    if [ -n "${EMO_VERIFY_PEER_SEND_CMD:-}" ]; then
        EMO_VERIFY_PEER_MARKER="$INBOUND_MARKER" \
            EMO_VERIFY_PEER_TARGET="$TARGET" \
            EMO_VERIFY_CHANNEL="$CHANNEL" \
            sh -c "$EMO_VERIFY_PEER_SEND_CMD" >"$WORK/peer/send.out" 2>"$WORK/peer/send.err" ||
            die "$EXIT_RECEIVE" "phase=send-marker result=FAIL: peer send command failed; see $WORK/peer/send.err"
        evidence "channel=$CHANNEL" "phase=send-marker" "result=PASS" \
            "marker=$INBOUND_MARKER" "source=peer-command"
    else
        [ "$NON_INTERACTIVE" -eq 0 ] ||
            die "$EXIT_RECEIVE" "phase=send-marker result=FAIL: no EMO_VERIFY_PEER_SEND_CMD and --non-interactive is set"
        printf '\n[%s] ACTION channel=%s target=%s\nSend this exact text from a real account to the bot (add the platform mention if the channel requires one):\n\n    %s\n\nWaiting up to %s seconds for the daemon to receive it...\n\n' \
            "$(timestamp_utc)" "$CHANNEL" "$TARGET" "$INBOUND_MARKER" "$INBOUND_TIMEOUT" >&2
        evidence "channel=$CHANNEL" "phase=await-operator-send" "marker=$INBOUND_MARKER" "source=operator"
    fi
fi

inbound_rc=0
wait_for_inbound || inbound_rc=$?
if [ "$inbound_rc" -eq 2 ]; then
    die "$EXIT_DAEMON" "phase=receive result=FAIL: daemon exited before the inbound marker arrived"
fi
if [ "$inbound_rc" -ne 0 ]; then
    die "$EXIT_RECEIVE" "phase=receive result=TIMEOUT marker=$INBOUND_MARKER after ${INBOUND_TIMEOUT}s"
fi
evidence "channel=$CHANNEL" "phase=receive" "result=PASS" "marker=$INBOUND_MARKER" "message_id=$INBOUND_MESSAGE_ID"

# --- reply through the official API ----------------------------------------

reply_out=$(HOME="$FAKE_HOME" EMO_HOME="$EMO_HOME" "$EMO_CLI" --home "$EMO_HOME" send \
    --channel "$CHANNEL_ID" --to "$TARGET" --text "$REPLY_MARKER" \
    --reply-to "$INBOUND_MESSAGE_ID" 2>"$DIAG/send.err") ||
    die "$EXIT_SEND" "phase=reply result=FAIL: emo send failed; see $DIAG/send.err"
REPLY_REF=$(printf '%s\n' "$reply_out" | jq -r '.message_id // empty')
REPLY_SIZE=$(printf '%s\n' "$reply_out" | jq -r '.size // 0')
[ -n "$REPLY_REF" ] ||
    die "$EXIT_SEND" "phase=reply result=FAIL: daemon did not return a SentRef"
[ "$REPLY_SIZE" = "${#REPLY_MARKER}" ] ||
    die "$EXIT_DRIFT" "phase=reply result=FAIL: SentRef size=$REPLY_SIZE, marker size=${#REPLY_MARKER}"
evidence "channel=$CHANNEL" "phase=reply" "result=PASS" "reply_marker=$REPLY_MARKER" \
    "sent_ref=$REPLY_REF" "size=$REPLY_SIZE"

# --- scan live artifacts, stop cleanly, scan final artifacts -----------------

run_scans
evidence "channel=$CHANNEL" "phase=leak-scan-live" "files=$SCAN_FILES_THIS_PASS" "hits=$TOTAL_HITS"

if [ "$CHANNEL" = mock ]; then
    if stop_pid "$DAEMON_PID" 15; then
        :
    else
        DAEMON_PID=""
        die "$EXIT_STOP" "phase=stop result=FAIL: fixture did not stop cleanly"
    fi
    DAEMON_PID=""
else
    stop_real_daemon || die "$EXIT_STOP" "phase=stop result=FAIL: emo-daemon did not stop cleanly"
fi
evidence "channel=$CHANNEL" "phase=stop" "result=PASS"

if [ "$CHANNEL" = mock ]; then
    [ -f "$WORK/evidence.json" ] ||
        die "$EXIT_DRIFT" "phase=reply-verification result=FAIL: fixture did not write evidence"
    expected_hash=$(sha256_hex "$REPLY_MARKER")
    jq -e --arg hash "$expected_hash" --arg reply "$INBOUND_MESSAGE_ID" --arg target "$TARGET" \
        --argjson size "${#REPLY_MARKER}" '
        (.outbound | length) == 1 and
        (.outbound[0].kind == "text") and
        (.outbound[0].conversation_id == $target) and
        (.outbound[0].reply_to == $reply) and
        (.outbound[0].body_hash == $hash) and
        (.outbound[0].body_size == $size)
    ' "$WORK/evidence.json" >/dev/null ||
        die "$EXIT_DRIFT" "phase=reply-verification result=FAIL: fixture did not record the expected reply"
    evidence "channel=$CHANNEL" "phase=reply-verification" "result=PASS" "body_hash=$expected_hash"
fi

run_scans
evidence "channel=$CHANNEL" "phase=leak-scan-final" "files=$SCAN_FILES_THIS_PASS" "hits=$TOTAL_HITS"

if [ "$TOTAL_HITS" -gt 0 ]; then
    evidence "channel=$CHANNEL" "phase=leak-scan" "result=FAIL" "hits=$TOTAL_HITS"
    while IFS= read -r hit; do
        [ -n "$hit" ] && printf '[%s] leak-hit path=%s\n' "$(timestamp_utc)" "$hit"
    done <<< "$ALL_HIT_PATHS"
    die "$EXIT_LEAK" "落盘检查 FAIL: $TOTAL_HITS hit(s); marker reached disk or diagnostics"
fi

printf '[%s] VERIFY PASS channel=%s inbound_marker=%s reply_marker=%s message_id=%s files=%s hits=0\n' \
    "$(timestamp_utc)" "$CHANNEL" "$INBOUND_MARKER" "$REPLY_MARKER" "$INBOUND_MESSAGE_ID" "$SCAN_FILES_THIS_PASS"
