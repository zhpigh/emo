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
EXIT_BINARY=3
EXIT_DAEMON=4
EXIT_RECEIVE=5
EXIT_SEND=6
EXIT_LEAK=7
EXIT_DRIFT=8
EXIT_STOP=9

usage() {
    cat <<'EOF'
Usage: scripts/dev/verify-channel.sh <channel> [options]

Channels: mock, feishu, dingtalk, qq, wecom, wechat, telegram, slack

Options:
  --bin-dir DIR        Directory containing emo, emo-daemon, and (for mock)
                       emo-verify-fixture (default: target/release, then
                       target/debug, then PATH)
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
telegram   EMO_TELEGRAM_BOT_TOKEN                                     chat:<numeric_chat_id>[:topic:<topic_id>]
slack      EMO_SLACK_APP_TOKEN EMO_SLACK_BOT_TOKEN                    channel:<channel_id> or dm:<app_dm_id>

Recommended: EMO_FEISHU_BOT_OPEN_ID. Optional overrides:
EMO_DINGTALK_ROBOT_CODE, EMO_QQ_API_BASE, EMO_QQ_TOKEN_URL,
EMO_WECOM_WS_URL, EMO_WECHAT_DESKTOP_APP_PATH,
EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX, EMO_WECHAT_DESKTOP_POLL_MS.

telegram and slack both receive over an outbound connection (Telegram Bot API
long polling / Slack Socket Mode), so neither needs a public ingress.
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
        telegram) printf '%s\n' "EMO_TELEGRAM_BOT_TOKEN" ;;
        slack) printf '%s\n' "EMO_SLACK_APP_TOKEN EMO_SLACK_BOT_TOKEN" ;;
        *) return 1 ;;
    esac
}

# Every environment variable this channel's daemon may legitimately read. The
# live daemon child starts from `env -i`, so only these names (and the fixed
# base allowlist) can reach it; credentials belonging to other channels cannot
# leak in. Optionals are included for operators who use non-default endpoints.
channel_env_vars() {
    case "$1" in
        feishu)
            printf '%s\n' "EMO_FEISHU_APP_ID EMO_FEISHU_APP_SECRET EMO_FEISHU_BOT_OPEN_ID EMO_FEISHU_DOMAIN"
            ;;
        dingtalk)
            printf '%s\n' "EMO_DINGTALK_CLIENT_ID EMO_DINGTALK_CLIENT_SECRET EMO_DINGTALK_ROBOT_CODE EMO_DINGTALK_API_BASE"
            ;;
        qq)
            printf '%s\n' "EMO_QQ_APP_ID EMO_QQ_CLIENT_SECRET EMO_QQ_API_BASE EMO_QQ_TOKEN_URL"
            ;;
        wecom)
            printf '%s\n' "EMO_WECOM_BOT_ID EMO_WECOM_BOT_SECRET EMO_WECOM_WS_URL"
            ;;
        wechat)
            printf '%s\n' "EMO_WECHAT_DESKTOP EMO_WECHAT_DESKTOP_APP_PATH EMO_WECHAT_DESKTOP_ALLOWED_TARGETS EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX EMO_WECHAT_DESKTOP_POLL_MS EMO_WECHAT_DESKTOP_AX_DENIED"
            ;;
        telegram)
            printf '%s\n' "EMO_TELEGRAM_BOT_TOKEN"
            ;;
        slack)
            printf '%s\n' "EMO_SLACK_APP_TOKEN EMO_SLACK_BOT_TOKEN"
            ;;
        *) return 1 ;;
    esac
}

# Copy the values of the named variables into a `name=value` array suitable for
# `env -i`. Empty or unset variables are skipped; values are never echoed.
collect_env() {
    local name value
    for name in "$@"; do
        value=$(var_value "$name")
        [ -n "$value" ] && COLLECTED_ENV+=("$name=$value")
    done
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
        die "$EXIT_BINARY" "emo binary not found; build with cargo build --workspace or set EMO_BIN/--bin-dir"
    emo=$(absolute_path "$emo")
    fixture=$(resolve_binary emo-verify-fixture EMO_VERIFY_FIXTURE_BIN "$BIN_DIR") ||
        die "$EXIT_BINARY" "emo-verify-fixture not found; build with: cargo build -p emo-testkit --bin emo-verify-fixture"
    fixture=$(absolute_path "$fixture")

    mkdir -p "$WORK/selftest/home"
    local selftest_home="$WORK/selftest/home"
    local happy_log="$WORK/selftest/happy.log"
    local negative_log="$WORK/selftest/negative.log"
    local isolation_log="$WORK/selftest/env-isolation.log"
    local isolation_leak="$WORK/selftest/outside-leak.log"
    local happy_rc=0
    local negative_rc=0
    local isolation_rc=0

    # Each inner run starts from `env -i`: only these variables exist, so an
    # operator's channel credentials or EMO_VERIFY_* variables cannot influence
    # it. This is what makes the outer self-test trustworthy.
    local -a inner_env=(
        env -i
        "HOME=$selftest_home"
        "PATH=$PATH"
        # Keep the inner work directory at the host temp depth: nesting it under
        # this run's work dir pushes the daemon socket past the ~104-byte
        # sun_path limit on macOS.
        "TMPDIR=${TMPDIR:-/tmp}"
        "LANG=${LANG:-C}"
        "EMO_BIN=$emo"
        "EMO_VERIFY_FIXTURE_BIN=$fixture"
    )

    if "${inner_env[@]}" "$SCRIPT_PATH" mock --bin-dir "$BIN_DIR" --timeout 30 \
        >"$happy_log" 2>&1; then
        happy_rc=0
    else
        happy_rc=$?
    fi

    if "${inner_env[@]}" "$SCRIPT_PATH" mock --bin-dir "$BIN_DIR" --timeout 30 --negative-control \
        >"$negative_log" 2>&1; then
        negative_rc=0
    else
        negative_rc=$?
    fi

    # Regression for the old false-PASS: an outer environment that asks the
    # fixture to leak outside the scan root must be ignored, because the inner
    # child never inherits those variables.
    rm -f "$isolation_leak"
    if "${inner_env[@]}" \
        "EMO_VERIFY_NEGATIVE_CONTROL=1" "EMO_VERIFY_LEAK_PATH=$isolation_leak" \
        "$SCRIPT_PATH" mock --bin-dir "$BIN_DIR" --timeout 30 \
        >"$isolation_log" 2>&1; then
        isolation_rc=0
    else
        isolation_rc=$?
    fi

    # Exit codes are passed through, except where the self-test itself detects a
    # semantic violation (unexpected success / missing required strings).
    if [ "$happy_rc" -ne 0 ]; then
        sed -n '1,200p' "$happy_log" >&2
        printf '[%s] FAIL self-test happy path failed with exit %s\n' "$(timestamp_utc)" "$happy_rc" >&2
        exit "$happy_rc"
    fi
    grep -q -F "VERIFY PASS channel=mock" "$happy_log" || {
        sed -n '1,200p' "$happy_log" >&2
        die "$EXIT_DRIFT" "self-test happy path did not print VERIFY PASS"
    }
    if [ "$negative_rc" -eq 0 ]; then
        sed -n '1,200p' "$negative_log" >&2
        die "$EXIT_DRIFT" "self-test negative control unexpectedly succeeded (exit 0); the leak scan is not failing closed"
    fi
    if [ "$negative_rc" -ne "$EXIT_LEAK" ]; then
        sed -n '1,200p' "$negative_log" >&2
        printf '[%s] FAIL self-test negative control failed at a different phase with exit %s (expected %s)\n' \
            "$(timestamp_utc)" "$negative_rc" "$EXIT_LEAK" >&2
        exit "$negative_rc"
    fi
    grep -q -F "落盘检查 FAIL" "$negative_log" || {
        sed -n '1,200p' "$negative_log" >&2
        die "$EXIT_DRIFT" "self-test negative control did not fail at the leak scan"
    }
    grep -q -F "leak-canary.log" "$negative_log" || {
        sed -n '1,200p' "$negative_log" >&2
        die "$EXIT_DRIFT" "self-test negative control did not name the planted leak path"
    }
    if [ "$isolation_rc" -ne 0 ]; then
        sed -n '1,200p' "$isolation_log" >&2
        printf '[%s] FAIL env-isolation case failed with exit %s\n' "$(timestamp_utc)" "$isolation_rc" >&2
        exit "$isolation_rc"
    fi
    if [ -e "$isolation_leak" ]; then
        printf '[%s] FAIL env-isolation: an outer EMO_VERIFY_* variable reached the fixture and wrote %s\n' \
            "$(timestamp_utc)" "$isolation_leak" >&2
        exit "$EXIT_DRIFT"
    fi

    # New channels must fail closed and name only the missing variables when no
    # credentials exist. The inner environment is credential-free by
    # construction, so this needs no real tokens and no network.
    local cred_channel cred_target cred_log cred_rc cred_var
    for cred_channel in telegram slack; do
        case "$cred_channel" in
            telegram) cred_target="chat:1" ; cred_var="EMO_TELEGRAM_BOT_TOKEN" ;;
            slack) cred_target="channel:C1" ; cred_var="EMO_SLACK_APP_TOKEN EMO_SLACK_BOT_TOKEN" ;;
        esac
        cred_log="$WORK/selftest/credentials-$cred_channel.log"
        cred_rc=0
        if "${inner_env[@]}" "$SCRIPT_PATH" "$cred_channel" --target "$cred_target" \
            --non-interactive --bin-dir "$BIN_DIR" >"$cred_log" 2>&1; then
            cred_rc=0
        else
            cred_rc=$?
        fi
        if [ "$cred_rc" -ne "$EXIT_CREDENTIALS" ]; then
            sed -n '1,100p' "$cred_log" >&2
            printf '[%s] FAIL self-test %s without credentials exited %s (expected %s)\n' \
                "$(timestamp_utc)" "$cred_channel" "$cred_rc" "$EXIT_CREDENTIALS" >&2
            exit "$EXIT_DRIFT"
        fi
        grep -q -F "$cred_var" "$cred_log" || {
            sed -n '1,100p' "$cred_log" >&2
            printf '[%s] FAIL self-test %s did not name %s\n' \
                "$(timestamp_utc)" "$cred_channel" "$cred_var" >&2
            exit "$EXIT_DRIFT"
        }
        evidence "suite=selftest" "case=missing-credentials" "channel=$cred_channel" \
            "result=PASS" "exit=$EXIT_CREDENTIALS"
    done

    evidence "suite=selftest" "case=happy-path" "result=PASS" "exit=0"
    evidence "suite=selftest" "case=negative-control" "result=PASS" "exit=$EXIT_LEAK" "leak=detected"
    evidence "suite=selftest" "case=env-isolation" "result=PASS" "exit=0" "outer_leak_ignored=1"
    printf '[%s] SELFTEST PASS\n' "$(timestamp_utc)"
}

# Run an emo client with a constructed environment: `env -i` plus the fixed
# base allowlist. Credential values are never part of this environment, and
# nothing from the operator's shell can reach it.
child() {
    env -i "${BASE_ENV[@]}" "$@"
}

run_doctor() {
    child "$EMO_CLI" --home "$EMO_HOME" doctor
}

run_scans() {
    local files=0
    scan_tree "$FAKE_HOME" "$INBOUND_MARKER" "$REPLY_MARKER"
    files=$((files + SCAN_FILE_COUNT))
    add_scan_results
    scan_tree "$DIAG" "$INBOUND_MARKER" "$REPLY_MARKER"
    files=$((files + SCAN_FILE_COUNT))
    add_scan_results
    # Children run with TMPDIR inside the work dir, so any system-temp write
    # they make lands here rather than in the host's shared temporary space.
    scan_tree "$WORK/tmp" "$INBOUND_MARKER" "$REPLY_MARKER"
    files=$((files + SCAN_FILE_COUNT))
    add_scan_results
    scan_file "workdir:evidence.json" "$WORK/evidence.json" "$INBOUND_MARKER" "$REPLY_MARKER"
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
        if json=$(child "$EMO_CLI" --home "$EMO_HOME" \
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
    child "$DAEMON_CLI" stop --home "$EMO_HOME" >/dev/null 2>"$DIAG/stop.err" || true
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
    die "$EXIT_BINARY" "emo binary not found; build with cargo build --workspace or set EMO_BIN/--bin-dir"
EMO_CLI=$(absolute_path "$EMO_CLI")

if [ "$CHANNEL" = mock ]; then
    FIXTURE_CLI=$(resolve_binary emo-verify-fixture EMO_VERIFY_FIXTURE_BIN "$BIN_DIR") ||
        die "$EXIT_BINARY" "emo-verify-fixture not found; build with: cargo build -p emo-testkit --bin emo-verify-fixture"
    FIXTURE_CLI=$(absolute_path "$FIXTURE_CLI")
    DAEMON_ENV_BIN="$WORK/absent-emo-daemon"
else
    DAEMON_CLI=$(resolve_binary emo-daemon EMO_DAEMON_BIN "$BIN_DIR") ||
        die "$EXIT_BINARY" "emo-daemon binary not found; build with cargo build --workspace or set EMO_DAEMON_BIN/--bin-dir"
    DAEMON_CLI=$(absolute_path "$DAEMON_CLI")
    DAEMON_ENV_BIN="$DAEMON_CLI"
fi

FAKE_HOME="$WORK/home"
EMO_HOME="$FAKE_HOME/emo-home"
LOGS="$FAKE_HOME/logs"
DIAG="$WORK/diagnostics"
mkdir -p "$EMO_HOME" "$LOGS" "$DIAG" "$WORK/peer" "$WORK/tmp"

# The fixed allowlist every child receives. `env -i` starts from an empty
# environment, so nothing here is inherited: credentials, Harness path
# overrides, and EMO_VERIFY_* variables only exist when this script adds them.
BASE_ENV=(
    "HOME=$FAKE_HOME"
    "EMO_HOME=$EMO_HOME"
    "EMO_DAEMON_BIN=$DAEMON_ENV_BIN"
    "TMPDIR=$WORK/tmp"
    "PATH=$PATH"
    "LANG=${LANG:-C}"
)

INBOUND_MARKER=$(make_marker in)
REPLY_MARKER=$(make_marker out)
start_scan_totals

evidence "channel=$CHANNEL" "phase=credentials" "result=PASS" \
    "required=\"$(channel_required_vars "$CHANNEL")\""

# --- start the daemon in an isolated home ----------------------------------

if [ "$CHANNEL" = mock ]; then
    FIXTURE_ENV=(
        "EMO_VERIFY_CONVERSATION=$TARGET"
        "EMO_VERIFY_INBOUND_MARKER=$INBOUND_MARKER"
        "EMO_VERIFY_INBOUND_MESSAGE_ID=verify-inbound-1"
        "EMO_VERIFY_EVIDENCE=$WORK/evidence.json"
    )
    if [ "$NEGATIVE_CONTROL" -eq 1 ]; then
        FIXTURE_ENV+=("EMO_VERIFY_NEGATIVE_CONTROL=1")
        FIXTURE_ENV+=("EMO_VERIFY_LEAK_PATH=$FAKE_HOME/leak-canary.log")
    fi
    env -i "${BASE_ENV[@]}" "${FIXTURE_ENV[@]}" "$FIXTURE_CLI" --home "$EMO_HOME" \
        >"$LOGS/fixture.log" 2>&1 &
    DAEMON_PID=$!
    evidence "channel=$CHANNEL" "phase=daemon-start" "mode=mock" "daemon=emo-verify-fixture" "home=$EMO_HOME"
else
    COLLECTED_ENV=()
    IFS=' ' read -r -a channel_var_names <<<"$(channel_env_vars "$CHANNEL")"
    collect_env "${channel_var_names[@]}"
    env -i "${BASE_ENV[@]}" "${COLLECTED_ENV[@]}" \
        "EMO_ALLOW_SEND=1" \
        "EMO_ALLOWED_CHANNELS=$CHANNEL_ID" \
        "EMO_ALLOWED_CONVERSATIONS=$TARGET" \
        "$DAEMON_CLI" run --home "$EMO_HOME" \
        >"$LOGS/daemon.log" 2>&1 &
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
    status_json=$(child "$EMO_CLI" --home "$EMO_HOME" \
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

reply_out=$(child "$EMO_CLI" --home "$EMO_HOME" send \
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
