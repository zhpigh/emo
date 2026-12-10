#!/usr/bin/env bash
# Observe only on live channels. The send/receipt exercises are synthetic only.
set +x +v  # Neither credentials nor received message bodies belong in traces.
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

Channels: mock, feishu, dingtalk, qq, wecom, wechat, discord, telegram, slack

Options:
  --bin-dir DIR        Directory containing emo, emo-daemon, and (for mock)
                       emo-verify-fixture (default: target/release, then
                       target/debug, then PATH)
  --target ID          Exact conversation to observe (or set EMO_VERIFY_TARGET)
  --sender-hash HASH   Live: expected envelope sender SHA-256 from trusted metadata
  --plugin-package DIR Live Feishu/WeCom: local reviewed package (no discovery)
  --manifest-sha256 H  Independently trusted digest of that exact plugin.json
  --timeout SECONDS    Seconds to wait for the inbound marker (default 300)
  --non-interactive    Never prompt (live observations always require a marker on stdin)
  --loopback           Synthetic-only branch: run the live orchestration against
                       a loopback fake daemon service (python3). It injects its
                       own synthetic credentials and never reads the operator's,
                       never contacts a platform, and never sends a real message.
  --keep               Keep the temporary home and logs after the run
  --list               Print the channel/credential matrix
  --mcp-stdio          With mock only, verify standard MCP and CLI read the
                       same fixture envelope before the explicit CLI reply
  --self-test          Run the offline happy path, MCP stdio comparison and
                       negative controls, env-isolation, env-wrapper,
                       loopback, and missing-credential cases
  --negative-control   Internal: make the mock fixture leak the marker on disk
  --mcp-negative-control
                       Internal: with --mcp-stdio, force a metadata mismatch
  -h, --help           Show this help

Live observation reads one fresh test marker (EMO-VERIFY-in-<32 lowercase hex>)
from stdin. Coordinate it independently; do not pass message text on the command
line. The verifier never drives a peer or sends a live reply. It cannot attest
peer delivery. Mock and loopback still exercise a synthetic send and receipt.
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
wechat     synthetic --loopback only (live operations paused)         synthetic target only
discord    EMO_DISCORD_BOT_TOKEN                                      channel:<snowflake_id>
telegram   EMO_TELEGRAM_BOT_TOKEN                                     chat:<numeric_chat_id>[:topic:<topic_id>]
slack      EMO_SLACK_APP_TOKEN EMO_SLACK_BOT_TOKEN                    channel:<channel_id> or dm:<app_dm_id>

Recommended: EMO_FEISHU_BOT_OPEN_ID. Optional overrides:
EMO_DINGTALK_ROBOT_CODE, EMO_QQ_API_BASE, EMO_QQ_TOKEN_URL,
EMO_WECOM_WS_URL, EMO_WECHAT_DESKTOP_APP_PATH,
EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX, EMO_WECHAT_DESKTOP_POLL_MS,
EMO_DISCORD_MESSAGE_CONTENT (0/1, default 1).

discord, telegram, and slack all receive over an outbound connection (Discord
Gateway WebSocket / Telegram Bot API long polling / Slack Socket Mode), so none
needs a public ingress. Discord additionally needs the Message Content intent
when EMO_DISCORD_MESSAGE_CONTENT=1 (the default).
EOF
}

channel_required_vars() {
    case "$1" in
        mock) ;;
        feishu) printf '%s\n' "EMO_FEISHU_APP_ID EMO_FEISHU_APP_SECRET" ;;
        dingtalk) printf '%s\n' "EMO_DINGTALK_CLIENT_ID EMO_DINGTALK_CLIENT_SECRET" ;;
        qq) printf '%s\n' "EMO_QQ_APP_ID EMO_QQ_CLIENT_SECRET" ;;
        wecom) printf '%s\n' "EMO_WECOM_BOT_ID EMO_WECOM_BOT_SECRET" ;;
        wechat) printf '%s\n' ;;
        discord) printf '%s\n' "EMO_DISCORD_BOT_TOKEN" ;;
        telegram) printf '%s\n' "EMO_TELEGRAM_BOT_TOKEN" ;;
        slack) printf '%s\n' "EMO_SLACK_APP_TOKEN EMO_SLACK_BOT_TOKEN" ;;
        *) return 1 ;;
    esac
}

# Every environment variable this channel's daemon may legitimately read. The
# live daemon child gets a constructed environment, so only these names (and the
# fixed base allowlist) can reach it; credentials belonging to other channels
# cannot leak in. Optionals are included for operators who use non-default
# endpoints.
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
        discord)
            printf '%s\n' "EMO_DISCORD_BOT_TOKEN EMO_DISCORD_MESSAGE_CONTENT"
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

# Copy the values of the named variables into a `name=value` array. Empty or
# unset variables are skipped; values are never echoed.
collect_env() {
    local name value
    for name in "$@"; do
        value=$(var_value "$name")
        [ -n "$value" ] && COLLECTED_ENV+=("$name=$value")
    done
    return 0 # An absent optional variable is not a collection failure.
}

# Channels that the synthetic loopback branch can drive.
loopback_channel_supported() {
    case "$1" in
        feishu|dingtalk|qq|wecom|wechat|discord|telegram|slack) return 0 ;;
        *) return 1 ;;
    esac
}

# A syntactically plausible synthetic target per channel, so the loopback branch
# needs no operator input and never reads a real conversation id.
loopback_default_target() {
    case "$1" in
        feishu) printf '%s' "oc_loopback_chat" ;;
        dingtalk) printf '%s' "user:loopback-staff" ;;
        qq) printf '%s' "user:loopback-openid" ;;
        wecom) printf '%s' "user:loopback-user" ;;
        wechat) printf '%s' "loopback-desktop-target" ;;
        discord) printf '%s' "channel:123456789012345678" ;;
        telegram) printf '%s' "chat:1" ;;
        slack) printf '%s' "channel:C0000000000" ;;
        *) return 1 ;;
    esac
}

# Build synthetic values for exactly this channel's variables. The loopback
# branch never reads the operator's environment for credentials.
synthetic_channel_env() {
    COLLECTED_ENV=()
    local name var_list
    var_list=$(channel_required_vars "$CHANNEL") || return 1
    for name in $var_list; do
        COLLECTED_ENV+=("$name=synthetic-$(printf '%s' "$name" | tr '[:upper:]' '[:lower:]')-$(random_hex 6)")
    done
}

# Every variable belonging to a different channel. The loopback fake service
# asserts that none of these names (and therefore no other channel's secret)
# reached it.
foreign_channel_vars() {
    local other
    for other in feishu dingtalk qq wecom wechat discord telegram slack; do
        [ "$other" = "$1" ] && continue
        channel_env_vars "$other" || return 1
    done
}

MODE=run
NEGATIVE_CONTROL=0
MCP_STDIO=0
MCP_NEGATIVE_CONTROL=0
LOOPBACK=0
CHANNEL=""
BIN_DIR="${EMO_BIN_DIR:-}"
BUILT_BIN_DIR=""  # Internal gate mode. Exact paths, no env/PATH fallback.
TARGET="${EMO_VERIFY_TARGET:-}"
SENDER_HASH=""
PLUGIN_PACKAGE=""
MANIFEST_SHA256=""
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
        --built-bin-dir)
            [ "$#" -ge 2 ] && [ -n "$2" ] || die "$EXIT_USAGE" "--built-bin-dir needs a value"
            BUILT_BIN_DIR="$2"
            shift 2
            ;;
        --target)
            [ "$#" -ge 2 ] || die "$EXIT_USAGE" "--target needs a value"
            TARGET="$2"
            shift 2
            ;;
        --sender-hash|--plugin-package|--manifest-sha256)
            [ "$#" -ge 2 ] || die "$EXIT_USAGE" "$1 needs a value"
            case "$1" in
                --sender-hash) SENDER_HASH=$2 ;;
                --plugin-package) PLUGIN_PACKAGE=$2 ;;
                --manifest-sha256) MANIFEST_SHA256=$2 ;;
            esac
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
        --mcp-stdio) MCP_STDIO=1; shift ;;
        --mcp-negative-control) MCP_NEGATIVE_CONTROL=1; shift ;;
        --loopback) LOOPBACK=1; shift ;;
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

# Pinned children use an exact filename in Cargo's effective artifact dir.
# Ordinary runs retain explicit overrides and the documented PATH fallback.
resolve_verifier_bin() {
    local name="$1" override="$2" binary
    if [ -n "$BUILT_BIN_DIR" ]; then
        binary="$BUILT_BIN_DIR/$name"
        [ -f "$binary" ] && [ -x "$binary" ] || return 1
    else
        binary=$(resolve_binary "$name" "$override" "$BIN_DIR") || return 1
    fi
    absolute_path "$binary"
}

run_selftest() {
    local emo fixture mcp

    # Static guard on this script's own call sites. The runtime assertion
    # further down proves the idiom works; this proves the script still uses
    # it, so a later edit cannot reintroduce the unguarded expansion
    # unnoticed. Linux CI runs bash 5, where the unguarded form would not fail
    # at all.
    #
    # The guard runs FIRST. It is a source-level check and depends on no
    # runtime state, so it can answer before anything else runs. That keeps
    # a source-level defect from being reported downstream as a mysterious
    # runtime failure of some later leg, and it keeps the guard's own verdict
    # observable end to end: a call site that breaks a later leg no longer
    # exits before the guard has had its say.
    #
    # WHAT THE CRITERION ASKS
    # -----------------------
    # The guard cannot know the runtime values of the variables around an
    # expansion, so the only sound question is the existential one: does
    # this expansion of the array abort in SOME runtime state? A form that
    # aborts in no state is safe. A form that aborts in some state must be
    # reported, because the guard cannot prove the safe state holds.
    #
    # The array is the subject of the guard, so the state that matters is
    # the one where the array is EMPTY. That is the state this script can
    # actually reach: a channel with no required variables leaves it empty,
    # and "run_constructed" then expands it with no elements at all.
    #
    # PART 1 -- THE ARRAY'S OWN CONSTRUCT
    # ------------------------------------
    # The operator after the subscript decides the verdict. Measured on macOS
    # system bash 3.2.57 with "A=()" and "set -euo pipefail", the operators
    # that ABORT on the empty array are:
    #
    #   (none)  ${A[@]}     -> A[@]: unbound variable
    #   "!"     ${A[@]!}    -> A[@]!: unbound variable
    #   "?"     ${A[@]?}    -> A[@]: parameter null or not set
    #   ":?"    ${A[@]:?}   -> A[@]: parameter null or not set
    #   ":"     ${A[@]:}    -> bad substitution
    #   ":="    ${A[@]:=x}  -> A[@]: bad array subscript
    #   "="     ${A[@]=x}   -> A[@]: bad array subscript
    #   "^"     ${A[@]^^}   -> A[@]^^: unbound variable
    #   ","     ${A[@],,}   -> A[@],,: unbound variable
    #   "@"     ${A[@]@Q}   -> A[@]@Q: unbound variable
    #   "~"     ${A[@]~}    -> A[@]~: unbound variable
    #
    # The operators that do NOT abort are a "+" or ":+" default, a "-" or
    # ":-" default, a "#" or "%" pattern modifier, a well-formed "/" pattern
    # substitution, and a ":offset" slice. Those leave the array itself
    # alone; they only decide whether the array's own word is evaluated.
    #
    # The script runs under "set -euo pipefail" (line 4), and that mode is
    # what the criterion has to model. It differs from a bare "set -u" for
    # two operators: "${A[@]:=x}" and "${A[@]:}" print an error but keep
    # going under "set -u", and ABORT under "set -euo pipefail". Printing
    # an error is not the same as aborting, so the stricter mode decides.
    #
    # Note the difference between "${A[@]!}" and "${!A[@]}". The first puts
    # the bang inside the subscript, which bash 3.2 reads as part of the
    # parameter name, so it aborts; the second is the real indirection and is
    # safe. Only the first is dangerous, and it has to be a candidate. The
    # first also expands correctly when the array is NON-empty, which is how
    # a test on a populated array would wrongly call it safe.
    #
    # The subscript decides one more case. An assignment to an element list
    # aborts with a bad array subscript, but "${A[0]=x}" is fine, because a
    # numeric index is a valid assignment target. A subscript that is
    # neither an element list nor a number -- "${A[foo]}" -- is itself an
    # expansion that can be unbound, so that construct is a candidate
    # whatever operator follows it.
    #
    # A "/" pattern substitution is safe when it is well formed --
    # "${A[@]/e/X}" does not abort on an empty array -- but the malformed
    # "${A[@]/}" has no pattern, and bash rejects the whole construct with a
    # bad substitution. So the "/" operator needs its own case.
    #
    # PART 2 -- A NESTED EXPANSION OF THE ARRAY
    # ------------------------------------------
    # A bare expansion of the array can also sit inside ANOTHER construct:
    # in another array's ":offset", in a subscript, in a pattern, in a
    # replacement, in a transform operand, or in a default word. Whether
    # that position is EVALUATED depends on the runtime state of the
    # enclosing variable, which a static reader cannot know:
    #
    #   "${ARR[@]-${A[@]}}"    the word is evaluated when ARR is EMPTY
    #   "${ARR[@]+${A[@]}}"    the word is evaluated when ARR is NOT empty
    #   "${ARR[@]:${A[@]}}"    the offset is evaluated when ARR is NOT empty
    #   "${ARR[${A[@]}]}"      the subscript is always evaluated
    #
    # So for every one of those positions there EXISTS a state in which the
    # nested expansion aborts, and the criterion reports a bare expansion
    # from every operand position. Reporting it unconditionally is what
    # keeps the guard from being weaker than the plain string search it
    # replaced, which caught these forms only because it ignored nesting
    # altogether.
    #
    # The one shape that is safe is a "+" or ":+" construct whose subject
    # IS the array: a lazy word is never evaluated while the array is
    # empty, so a bare expansion nested inside it is never reached. That is
    # what makes every spelling of the "+" guard safe, including the mixed
    # ones, and it is why the backstop below requires the canonical "[@]"
    # spelling.
    #
    # The "[@]" and "[*]" guards are NOT semantically equivalent. The "[@]"
    # guard keeps one variable per element, while the "[*]" guard collapses
    # the array into a single space-joined word, so a second credential
    # would silently stop arriving as its own variable. Only the "[@]" guard
    # preserves per-element semantics, which is why the backstop below
    # requires the canonical "[@]" spelling. The mixed spellings are safe,
    # but they are not the canonical one either.
    #
    # The array name is assembled at runtime from a separate variable, so
    # this guard's own source lines cannot match it. The dollar sign must
    # stay separate from the array name: a candidate that started at
    # "COLLECTED_ENV[" would match the lines that build the candidates
    # themselves, because those lines carry no dollar sign. Comments are
    # stripped first, so prose that mentions the array is not mistaken for
    # a call site.
    local dollar name guard_ref canonical_guard unguarded_sites guard_rc form_count
    dollar='$'
    name='COLLECTED_ENV'
    guard_ref="${dollar}{${name}[@]+"
    # The backstop requires the CANONICAL "[@]" spelling, not just any "+"
    # guard: the "[*]" guard collapses the array into one space-joined word,
    # so a second credential would silently stop arriving as its own
    # variable. The full canonical construct is "${COLLECTED_ENV[@]+\"${COLLECTED_ENV[@]}\"}".
    canonical_guard="${dollar}{${name}[@]+\"${dollar}{${name}[@]}\"}"
    guard_rc=0
    unguarded_sites=$(awk -v name="$name" '

        function strip_comment(s,   i, c, out, n, in_sq, in_dq, prev) {
            n = length(s)
            out = ""
            in_sq = 0
            in_dq = 0
            prev = ""
            for (i = 1; i <= n; i++) {
                c = substr(s, i, 1)
                if (in_sq) {
                    if (c == "\047") in_sq = 0
                } else if (in_dq) {
                    if (c == "\\") {
                        out = out c
                        i++
                        out = out substr(s, i, 1)
                        prev = ""
                        continue
                    }
                    if (c == "\"") in_dq = 0
                } else {
                    if (c == "\047") {
                        in_sq = 1
                    } else if (c == "\"") {
                        in_dq = 1
                    } else if (c == "#" && (prev == "" || prev == " " || prev == "\t")) {
                        break
                    }
                }
                out = out c
                prev = c
            }
            return out
        }
        function is_name_char(c) {
            return (c ~ /^[A-Za-z0-9_]$/)
        }
        function matching_brace(s, start,   i, n, c, depth, in_sq, in_dq) {
            n = length(s)
            depth = 0
            in_sq = 0
            in_dq = 0
            for (i = start; i <= n; i++) {
                c = substr(s, i, 1)
                if (in_sq) {
                    if (c == "\047") in_sq = 0
                    continue
                }
                if (in_dq) {
                    if (c == "\\") { i++; continue }
                    if (c == "\"") { in_dq = 0; continue }
                    if (c == "{") depth++
                    else if (c == "}") {
                        depth--
                        if (depth == 0) return i
                    }
                    continue
                }
                if (c == "\047") { in_sq = 1; continue }
                if (c == "\"") { in_dq = 1; continue }
                if (c == "{") depth++
                else if (c == "}") {
                    depth--
                    if (depth == 0) return i
                }
            }
            return 0
        }
        # Find the "]" that closes the subscript starting at "start". A
        # subscript may itself contain a nested expansion, so the scan has
        # to skip over a balanced "${...}".
        function matching_bracket(s, start,   i, n, c, depth, b) {
            n = length(s)
            depth = 0
            for (i = start; i <= n; i++) {
                c = substr(s, i, 1)
                if (c == "$" && substr(s, i + 1, 1) == "{") {
                    b = matching_brace(s, i + 1)
                    if (b == 0) return 0
                    i = b
                    continue
                }
                if (c == "[") depth++
                else if (c == "]") {
                    depth--
                    if (depth == 0) return i
                }
            }
            return 0
        }
        # Split one construct into its parts: the name, the subscript, the
        # operator, and the word that follows the operator.
        # Split one construct into its parts: the prefix, the name, the
        # subscript, the operator, and the operand that follows it.
        #
        # The prefix is the "!" or "#" that may sit between "${" and the
        # name. It changes what the construct READS, so it is part of the
        # judgement: "${#A[@]}" takes the LENGTH of the array and never
        # aborts, while "${!A[0]}" reads one ELEMENT and is unbound when
        # the array has none.
        #
        # The operand is the text that follows the operator. It is kept
        # whole, because for a slice the offset and the length are both
        # operands and both have to be scanned.
        function parse_construct(content,   i, n, c, j, c1, c2) {
            n = length(content)
            i = 1
            c_prefix = ""
            c1 = substr(content, 1, 1)
            if (c1 == "!" || c1 == "#") {
                c_prefix = c1
                content = substr(content, 2)
                n = length(content)
            }
            i = 1
            while (i <= n && is_name_char(substr(content, i, 1))) i++
            c_name = substr(content, 1, i - 1)
            c_sub = ""
            c_sub_kind = "none"
            c_ops = ""
            c_word = ""
            c_op = "unknown"
            if (substr(content, i, 1) == "[") {
                j = matching_bracket(content, i)
                if (j > 0) {
                    c_sub = substr(content, i + 1, j - i - 1)
                    c_ops = substr(content, j + 1)
                    if (c_sub == "@" || c_sub == "*") c_sub_kind = "elem"
                    else if (c_sub ~ /^[0-9]+$/) c_sub_kind = "num"
                    else c_sub_kind = "other"
                } else {
                    c_ops = substr(content, i)
                    c_sub_kind = "other"
                }
            } else {
                c_ops = substr(content, i)
            }
            c1 = substr(c_ops, 1, 1)
            c2 = substr(c_ops, 2, 1)
            if (c_ops == "") c_op = "plain"
            else if (c1 == "+") { c_op = "plus"; c_word = substr(c_ops, 2) }
            else if (c1 == ":") {
                if (c2 == "+") { c_op = "cplus"; c_word = substr(c_ops, 3) }
                else if (c2 == "-") { c_op = "cminus"; c_word = substr(c_ops, 3) }
                else if (c2 == "=") { c_op = "cequals"; c_word = substr(c_ops, 3) }
                else if (c2 == "?") { c_op = "cquestion"; c_word = substr(c_ops, 3) }
                else if (c2 == "") c_op = "badcolon"
                else c_op = "slice"
            }
            else if (c1 == "-") { c_op = "minus"; c_word = substr(c_ops, 2) }
            else if (c1 == "=") { c_op = "equals"; c_word = substr(c_ops, 2) }
            else if (c1 == "?") { c_op = "question"; c_word = substr(c_ops, 2) }
            else if (c1 == "!") c_op = "bang"
            else if (c1 == "#") {
                c_op = (c2 == "#") ? "hash2" : "hash"
                c_word = (c2 == "#") ? substr(c_ops, 3) : substr(c_ops, 2)
            }
            else if (c1 == "%") {
                c_op = (c2 == "%") ? "pct2" : "pct"
                c_word = (c2 == "%") ? substr(c_ops, 3) : substr(c_ops, 2)
            }
            else if (c1 == "/") {
                c_op = (c2 == "/") ? "slash2" : "slash"
                c_word = (c2 == "/") ? substr(c_ops, 3) : substr(c_ops, 2)
            }
            else if (c1 == "^") {
                c_op = (c2 == "^") ? "caret2" : "caret"
                c_word = (c2 == "^") ? substr(c_ops, 3) : substr(c_ops, 2)
            }
            else if (c1 == ",") {
                c_op = (c2 == ",") ? "comma2" : "comma"
                c_word = (c2 == ",") ? substr(c_ops, 3) : substr(c_ops, 2)
            }
            else if (c1 == "@") { c_op = "at"; c_word = substr(c_ops, 3) }
            else if (c1 == "~") { c_op = "tilde"; c_word = substr(c_ops, 2) }
        }
        # The states a variable can be in, as a STRING of letters:
        #
        #   u   the variable does not exist
        #   e   the variable exists and holds no elements
        #   f   the variable exists and holds at least one element
        #
        # The state of a construct is the set of states in which it is
        # evaluated. It is a string, not a bit mask, because the awk on
        # macOS is the BWK awk, which has no bitwise operators.
        #
        # The array this guard protects is ALWAYS assigned before it is
        # expanded, so it is never "u": it is either empty (a channel with
        # no required variables) or populated. Any other variable can be
        # unset, so a construct of another variable is judged over all
        # three.
        function st_array() { return "ef" }
        function st_free() { return "uef" }
        # Is a state of the set in the set?
        function st_in(set, state) { return index(set, state) > 0 }
        # The states of the set that are also in the other set.
        function st_and(a, b,   i, c, out) {
            out = ""
            for (i = 1; i <= length(a); i++) {
                c = substr(a, i, 1)
                if (index(b, c) > 0) out = out c
            }
            return out
        }
        # The subject aborts and the operand is reached, per (prefix,
        # operator, subscript kind).
        #
        # Both facts are MEASURED, not assumed. Every cell was executed as
        # a script file under "set -euo pipefail", on bash 3.2.57 and on
        # bash 5.2.37, and the verdict was whether a MARKER LINE placed
        # after the form was REACHED: printing an error is not aborting.
        # The masks below are the union of the two versions, because the
        # script runs under bash 3.2 on the macOS CI lane and under bash 5
        # on the ubuntu lane, so a form that aborts in either version has
        # to be reported.
        #
        #   S  the states in which the SUBJECT itself aborts
        #   O  the states in which the OPERAND is evaluated
        #
        # An operand is "reached" in a state when the form with an unbound
        # operand aborts there and the form with a constant operand does
        # not: if the constant form already aborts, the abort came from
        # the subject and says nothing about the operand.
        #
        # The table is GENERATED, not written by hand. Regenerate it with
        # scripts/dev/derive-guard-table.py and paste the result here.
        function op_masks() {
            if (c_prefix == "" && c_op == "plain") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "plus") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = ""; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "cplus") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = ""; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "minus") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "eu"; return }
                if (c_sub_kind == "num") { c_S = ""; c_O = "eu"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = ""; c_O = "eu"; return }
            }
            if (c_prefix == "" && c_op == "cminus") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "eu"; return }
                if (c_sub_kind == "num") { c_S = ""; c_O = "eu"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = ""; c_O = "eu"; return }
            }
            if (c_prefix == "" && c_op == "equals") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = ""; c_O = "eu"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = ""; c_O = "eu"; return }
            }
            if (c_prefix == "" && c_op == "cequals") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = ""; c_O = "eu"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = ""; c_O = "eu"; return }
            }
            if (c_prefix == "" && c_op == "question") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "cquestion") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "bang") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "hash") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "hash2") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "pct") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "pct2") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "slash") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "slash2") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "caret") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "caret2") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "comma") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "comma2") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "at") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "tilde") {
                if (c_sub_kind == "elem") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "badcolon") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "" && c_op == "slice") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = "f"; return }
            }
            if (c_prefix == "" && c_op == "slicelen") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "eu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = "f"; return }
            }
            if (c_prefix == "!" && c_op == "plain") {
                if (c_sub_kind == "elem") { c_S = ""; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "plus") {
                if (c_sub_kind == "elem") { c_S = "fu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "u"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "u"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "cplus") {
                if (c_sub_kind == "elem") { c_S = "fu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "u"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "u"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "minus") {
                if (c_sub_kind == "elem") { c_S = "fu"; c_O = "ef"; return }
                if (c_sub_kind == "num") { c_S = "u"; c_O = "ef"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "u"; c_O = "ef"; return }
            }
            if (c_prefix == "!" && c_op == "cminus") {
                if (c_sub_kind == "elem") { c_S = "fu"; c_O = "ef"; return }
                if (c_sub_kind == "num") { c_S = "u"; c_O = "ef"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "u"; c_O = "ef"; return }
            }
            if (c_prefix == "!" && c_op == "equals") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = "f"; return }
            }
            if (c_prefix == "!" && c_op == "cequals") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = "f"; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = "f"; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = "f"; return }
            }
            if (c_prefix == "!" && c_op == "question") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "cquestion") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "bang") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "hash") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "hash2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "pct") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "pct2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "slash") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "slash2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "caret") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "caret2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "comma") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "comma2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "at") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "tilde") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "badcolon") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "slice") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "!" && c_op == "slicelen") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "plain") {
                if (c_sub_kind == "elem") { c_S = "u"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "u"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "eu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "plus") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "cplus") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "minus") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "cminus") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "equals") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "cequals") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "question") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "cquestion") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "bang") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "hash") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "hash2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "pct") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "pct2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "slash") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "slash2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "caret") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "caret2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "comma") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "comma2") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "at") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "tilde") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "badcolon") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "slice") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            if (c_prefix == "#" && c_op == "slicelen") {
                if (c_sub_kind == "elem") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "num") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "name") { c_S = "efu"; c_O = ""; return }
                if (c_sub_kind == "scalar") { c_S = "efu"; c_O = ""; return }
            }
            c_S = "uef"; c_O = "uef"; return
        }
        # Judge a construct whose subject IS the array.
        #
        #   st     the states of the array in which this construct is
        #          evaluated. A nested construct is judged against the
        #          states in which it is actually reached, which is what
        #          makes the canonical guard safe.
        #   arith  whether this construct sits in an ARITHMETIC context.
        function judge_own(content, st, arith) {
            parse_construct(content)
            # A subscript that is neither an element list nor a number is
            # itself an expansion that can be unbound, so the whole
            # construct aborts unless that name happens to be set. A static
            # reader cannot know, so it is a candidate.
            if (c_sub_kind == "other") return 1
            if (arith) {
                # In an arithmetic context only the VALUE of the
                # construct matters: bash re-parses the expanded words as
                # arithmetic expressions, so a credential value such as
                # "abc123" is taken apart and its "abc123" is read as a
                # variable name, which is not set. The value aborts only
                # when the array holds something, so an empty array is
                # safe here.
                #
                # A "#" prefix is the exception: it takes the LENGTH,
                # which is a number, and a number is always valid
                # arithmetic.
                if (c_prefix == "#") return 0
                return st_in(st, "f") ? 1 : 0
            }
            # A "/" pattern substitution is safe when it is well formed --
            # "${A[@]/e/X}" does not abort -- but the malformed "${A[@]/}"
            # has no pattern, and bash rejects the whole construct with a
            # bad substitution. So the "/" operator needs its own case.
            if (c_op == "slash" && c_word == "") return 1
            op_masks()
            # The subject aborts in a state the array can be in. The empty
            # state is reachable: a channel with no required variables
            # leaves the array empty. The full state is reachable too, and
            # that is where a numeric subscript bites: on bash 5
            # "${A[0]}" is an unbound variable even when the array has
            # elements.
            if (st_and(c_S, st) != "") return 1
            # The operand is evaluated only in the states the table names.
            # When it is evaluated, a nested expansion inside it can
            # abort, so the operand has to be scanned -- and it is scanned
            # in exactly those states, because a nested construct is
            # judged against the states in which it is reached.
            if (st_and(c_O, st) == "") return 0
            if (c_op == "slice") {
                # A ":offset" slice does not touch the value of the array,
                # but the OFFSET and the LENGTH are operands, and they are
                # evaluated. They are also ARITHMETIC contexts, so a
                # nested expansion in an offset or a length is a
                # candidate whenever the slice is reached.
                return scan_text(c_ops, st_and(c_O, st), 1, 1)
            }
            # Every other operand is a value, a pattern or a replacement.
            # It is not an arithmetic context, so a nested expansion is
            # judged on its own merits, in the state in which the operand
            # is evaluated.
            #
            # The LAZY case needs care. A "+" or ":+" word is evaluated
            # only when the array is POPULATED, and a bare expansion of a
            # POPULATED array is not unbound. That is why the canonical
            # guard never aborts, and it is why the
            # exemption has to be narrow: it holds only when the thing
            # nested in the word is a bare expansion of the SAME array.
            #
            #   ${A[@]+...}      the same array  -> safe
            #   ${A[@]+...}      another array   -> a candidate:
            #                                  that the variable state is
            #                                  independent of the the array
            #   "${A[@]+${A[@]:${A[@]}}}"  a slice of it   -> a candidate:
            #                                  an offset is an arithmetic
            #                                  context
            if (c_op == "plus" || c_op == "cplus") {
                return scan_lazy_word(c_word, st_and(c_O, st))
            }
            return scan_text(c_word, st_and(c_O, st), 0, 1)
        }
        # Scan the word of a LAZY operator, that is a "+" or ":+" default.
        #
        # The word is evaluated only when the array is POPULATED, so it is
        # judged in the populated state. A bare expansion of the array
        # itself is safe there: the array is populated, so it is not
        # unbound. Anything else in the word is judged on its own merits:
        #
        #   a bare expansion of ANOTHER variable is a candidate, because
        #   that the variable state is independent of the the array;
        #   a SLICE or a SUBSCRIPT of the array is a candidate, because it
        #   is an arithmetic context: bash re-parses the expanded words
        #   as arithmetic expressions, so a credential value such as
        #   "abc123" is taken apart and its "abc123" is read as a
        #   variable name, which is not set.
        function scan_lazy_word(word, st) {
            if (word == "") return 0
            return scan_text(word, st, 0, 2)
        }
        # Judge a construct of some OTHER variable.
        #
        # Every operand position is a candidate. Whether a position is
        # EVALUATED depends on the runtime state of the other variable: a
        # "-" or ":-" word is evaluated when that variable is EMPTY, a "+"
        # or ":+" word when it is NOT empty, a ":offset" slice when it is
        # NOT empty, and a subscript always. So for every one of those
        # positions there EXISTS a state in which the nested expansion of
        # the array aborts, and a static reader cannot rule that state out.
        # The bare expansion is therefore reported from every position.
        #
        # The other variable has a state of its own, which is independent
        # of the array state, so it is judged over all three states. The
        # array state that reaches this construct is passed through
        # unchanged: the array is the same variable at every depth.
        function judge_other(content, st) {
            parse_construct(content)
            if (c_sub_kind == "other") return 1
            op_masks()
            if (st_and(c_S, st_free()) != "") return 1
            if (st_and(c_O, st_free()) == "") return 0
            if (c_op == "slice") {
                return scan_text(c_ops, st, 1, 1)
            }
            return scan_text(c_word, st, 0, 1)
        }
        # Look for the array inside a construct of another variable, without
        # reporting the other variable itself. This is the top-level mode:
        # the guard is about the array, so an unrelated construct that can
        # abort is not a finding on its own -- but the array may still be
        # nested inside it, and then it is.
        function descend_other(content, st) {
            parse_construct(content)
            if (c_sub_kind != "none" && c_sub_kind != "elem" && c_sub_kind != "num") {
                if (scan_text(c_sub, st, 1, 0)) return 1
            }
            if (c_op == "slice") return scan_text(c_ops, st, 1, 0)
            return scan_text(c_word, st, 0, 0)
        }
        # Judge one construct found in a piece of text.
        #
        #   mode 0  top level: only the array is a finding. A construct of
        #           another variable is not a finding on its own, but the
        #           array may be nested inside it.
        #   mode 1  nested inside the array: the enclosing construct can
        #           abort too, so a construct of another variable is a
        #           finding as well.
        #   mode 2  inside the word of a LAZY operator. The word is
        #           evaluated only when the array is populated, so a bare
        #           expansion of the array itself is safe there, while
        #           anything else is judged on its own merits.
        function scan_construct(content, st, arith, mode) {
            parse_construct(content)
            if (c_name == name) {
                if (mode == 2) return judge_own_lazy(content, st)
                return judge_own(content, st, arith)
            }
            if (mode == 1) return judge_other(content, st)
            if (mode == 2) return judge_other_lazy(content, st)
            return descend_other(content, st)
        }
        # Judge the array when it appears in the word of a LAZY operator.
        #
        # The word is evaluated only when the array is POPULATED, so the
        # array is not unbound there and a bare expansion is safe. That is
        # what makes the canonical guard safe.
        #
        # But a SLICE or a SUBSCRIPT of the array is not a bare expansion:
        # it is an arithmetic context, and bash re-parses the expanded
        # words as arithmetic expressions, so a credential value such as
        # "abc123" is taken apart and its "abc123" is read as a variable
        # name, which is not set.
        function judge_own_lazy(content, st) {
            parse_construct(content)
            if (c_sub_kind == "other") return 1
            if (c_op == "slice" || c_op == "slicelen") return 1
            if (c_prefix == "#") return 0
            if (c_prefix == "!") {
                # "${!A[@]}" takes the KEYS of the array, which exist
                # whenever the array has elements, so it is safe. But
                # "${!A[0]}" reads one ELEMENT, and an element that is
                # not there is unbound.
                if (c_sub_kind == "elem") return 0
                if (c_sub_kind == "num") return st_in(st, "f") ? 1 : 0
                return 1
            }
            # A bare expansion, a pattern or a replacement of the array.
            # The array is populated here, so none of them is unbound.
            # But an assignment to an element list aborts with a bad array
            # subscript when the array is empty, and it is not empty here.
            return 0
        }
        # Judge a construct of ANOTHER variable in the word of a lazy
        # operator. That the variable state is independent of the the array,
        # so it can be unset while the array is populated.
        function judge_other_lazy(content, st) {
            return judge_other(content, st)
        }
        function handle_dollar(s, i, st, arith, mode,   c, nlen, cstart, cclose, content, nxt, verdict) {
            nlen = length(name)
            c = substr(s, i + 1, 1)
            if (c != "{") {
                if (substr(s, i + 1, nlen) == name \
                    && !is_name_char(substr(s, i + 1 + nlen, 1))) {
                    g_next = i + 1 + nlen
                    return 1
                }
                g_next = i + 1
                return 0
            }
            cstart = i + 2
            cclose = matching_brace(s, i + 1)
            if (cclose == 0) { g_next = length(s) + 1; return 0 }
            nxt = cclose + 1
            content = substr(s, cstart, cclose - cstart)
            verdict = scan_construct(content, st, arith, mode)
            # g_next is assigned only after the verdict is computed, because
            # judge and scan_text may recurse and overwrite it.
            g_next = nxt
            return verdict
        }
        # Scan a piece of text for an expansion of the array that can abort.
        #
        #   st     the states of the array in which this text is evaluated
        #   arith  whether this text is an ARITHMETIC context. A
        #          subscript, an offset and a length are: bash re-parses
        #          the expanded words as arithmetic expressions, so a
        #          credential value such as "abc123" is taken apart and
        #          its "abc123" is read as a variable name, which is not
        #          set.
        #   mode   0 at the top level of a line, 1 inside the array
        function scan_text(s, st, arith, mode,   i, n, c) {
            n = length(s)
            i = 1
            while (i <= n) {
                c = substr(s, i, 1)
                if (c == "\047") {
                    i++
                    while (i <= n && substr(s, i, 1) != "\047") i++
                    i++
                    continue
                }
                if (c == "\"") {
                    i++
                    while (i <= n) {
                        c = substr(s, i, 1)
                        if (c == "\\") { i += 2; continue }
                        if (c == "\"") { i++; break }
                        if (c == "$") {
                            if (handle_dollar(s, i, st, arith, mode)) return 1
                            i = g_next
                            continue
                        }
                        i++
                    }
                    continue
                }
                if (c == "$") {
                    if (handle_dollar(s, i, st, arith, mode)) return 1
                    i = g_next
                    continue
                }
                i++
            }
            return 0
        }
        {
            body = strip_comment($0)
            if (body ~ /^[ \t]*$/) next
            # The array is always assigned before it is expanded, so the
            # states it can be in are "empty" and "full". The scan starts
            # at the top level of the line, so only the array is a finding
            # there; a construct of another variable is a finding only
            # once the scan is nested inside the array.
            if (scan_text(body, st_array(), 0, 0)) print NR ": " $0
        }
    ' "$SCRIPT_PATH") || guard_rc=$?
    # Count the aborting operator forms the criterion knows about. The count
    # is computed, not hardcoded, so it cannot drift away from the table
    # above when the table changes.
    form_count=$(awk '
        function is_name_char(c) { return (c ~ /^[A-Za-z0-9_]$/) }
        function parse_construct(content,   i, n, c, j, c1, c2) {
            n = length(content)
            i = 1
            while (i <= n && is_name_char(substr(content, i, 1))) i++
            c_sub_kind = "none"
            c_ops = substr(content, i)
            if (substr(content, i, 1) == "[") {
                j = index(substr(content, i), "]")
                if (j > 0) {
                    c_sub = substr(content, i + 1, j - 1)
                    c_ops = substr(content, i + j)
                    if (c_sub == "@" || c_sub == "*") c_sub_kind = "elem"
                    else if (c_sub ~ /^[0-9]+$/) c_sub_kind = "num"
                    else c_sub_kind = "other"
                } else {
                    c_sub_kind = "other"
                }
            }
            c1 = substr(c_ops, 1, 1)
            c2 = substr(c_ops, 2, 1)
            if (c_ops == "") c_op = "plain"
            else if (c1 == "+") c_op = "plus"
            else if (c1 == ":") {
                if (c2 == "+") c_op = "cplus"
                else if (c2 == "-") c_op = "cminus"
                else if (c2 == "=") c_op = "cequals"
                else if (c2 == "?") c_op = "cquestion"
                else if (c2 == "") c_op = "badcolon"
                else c_op = "slice"
            }
            else if (c1 == "-") c_op = "minus"
            else if (c1 == "=") c_op = "equals"
            else if (c1 == "?") c_op = "question"
            else if (c1 == "!") c_op = "bang"
            else if (c1 == "#") c_op = (c2 == "#") ? "hash2" : "hash"
            else if (c1 == "%") c_op = (c2 == "%") ? "pct2" : "pct"
            else if (c1 == "/") c_op = (c2 == "/") ? "slash2" : "slash"
            else if (c1 == "^") c_op = (c2 == "^") ? "caret2" : "caret"
            else if (c1 == ",") c_op = (c2 == ",") ? "comma2" : "comma"
            else if (c1 == "@") c_op = "at"
            else if (c1 == "~") c_op = "tilde"
        }
        # The operators that abort on the empty array, and the ones that do
        # not. The count is the size of the aborting set.
        function aborts(op, sub_kind) {
            if (sub_kind == "other") return 1
            if (op == "plus" || op == "cplus") return 0
            if (op == "minus" || op == "cminus") return 0
            if (op == "equals" || op == "cequals") { if (sub_kind == "elem") return 1; return 0 }
            if (op == "hash" || op == "hash2") return 0
            if (op == "pct" || op == "pct2") return 0
            if (op == "slice") return 0
            if (op == "slash" || op == "slash2") return 0
            if (op == "question" || op == "cquestion") return 1
            if (op == "bang") return 1
            if (op == "caret" || op == "caret2") return 1
            if (op == "comma" || op == "comma2") return 1
            if (op == "at") return 1
            if (op == "tilde") return 1
            if (op == "badcolon") return 1
            return 1
        }
        BEGIN {
            n = split("plain bang question cquestion badcolon cequals equals caret caret2 comma comma2 at tilde", list, " ")
            for (i = 1; i <= n; i++) {
                if (aborts(list[i], "elem")) count++
            }
            print count
        }
    ' </dev/null) || form_count=0
    if [ "$guard_rc" -ne 0 ]; then
        printf '[%s] FAIL self-test could not evaluate the COLLECTED_ENV expansion guard (awk exit %s)\n' \
            "$(timestamp_utc)" "$guard_rc" >&2
        exit "$EXIT_DRIFT"
    fi
    if [ -n "$unguarded_sites" ]; then
        printf '[%s] FAIL self-test found an unguarded COLLECTED_ENV expansion: %s\n' \
            "$(timestamp_utc)" "$unguarded_sites" >&2
        exit "$EXIT_DRIFT"
    fi
    if ! grep -qF "$canonical_guard" "$SCRIPT_PATH"; then
        printf '[%s] FAIL self-test found no canonical guarded COLLECTED_ENV expansion\n' \
            "$(timestamp_utc)" >&2
        exit "$EXIT_DRIFT"
    fi
    evidence "suite=selftest" "case=empty-array-expansion-static" "result=PASS" \
        "guarded_sites=all" "unguarded=none" "forms=$form_count"
    emo=$(resolve_verifier_bin emo EMO_BIN) ||
        die "$EXIT_BINARY" "emo binary not found; build with cargo build --workspace or set EMO_BIN/--bin-dir"
    fixture=$(resolve_verifier_bin emo-verify-fixture EMO_VERIFY_FIXTURE_BIN) ||
        die "$EXIT_BINARY" "emo-verify-fixture not found; build with: cargo build -p emo-testkit --bin emo-verify-fixture"
    mcp=$(resolve_verifier_bin emo-mcp EMO_MCP_BIN) ||
        die "$EXIT_BINARY" "emo-mcp binary not found; build with: cargo build -p emo-mcp --bin emo-mcp"

    mkdir -p "$WORK/selftest/home"
    local selftest_home="$WORK/selftest/home"
    local happy_log="$WORK/selftest/happy.log"
    local negative_log="$WORK/selftest/negative.log"
    local mcp_negative_log="$WORK/selftest/mcp-negative.log"
    local isolation_log="$WORK/selftest/env-isolation.log"
    local isolation_leak="$WORK/selftest/outside-leak.log"
    local happy_rc=0
    local negative_rc=0
    local mcp_negative_rc=0
    local isolation_rc=0

    # Each inner run gets a constructed environment: every inherited exported
    # variable is removed and only these names are exported, so an operator's
    # channel credentials or EMO_VERIFY_* variables cannot influence it. The
    # values are never placed in a process argv (no `env` wrapper assignment).
    local -a inner_env=(
        "HOME=$selftest_home"
        "PATH=$PATH"
        # Keep the inner work directory at the host temp depth: nesting it under
        # this run's work dir pushes the daemon socket past the ~104-byte
        # sun_path limit on macOS.
        "TMPDIR=${TMPDIR:-/tmp}"
        "LANG=${LANG:-C}"
    )
    local -a pin_args=()
    if [ -n "$BUILT_BIN_DIR" ]; then
        # Exercise the same pinning in each nested run with the gate's poison
        # overrides still present. The exact artifact dir is the sole selector.
        inner_env+=("EMO_BIN=${EMO_BIN-}" "EMO_MCP_BIN=${EMO_MCP_BIN-}"
            "EMO_VERIFY_FIXTURE_BIN=${EMO_VERIFY_FIXTURE_BIN-}")
        pin_args=(--built-bin-dir "$BUILT_BIN_DIR")
    else
        inner_env+=("EMO_BIN=$emo" "EMO_MCP_BIN=$mcp" "EMO_VERIFY_FIXTURE_BIN=$fixture")
    fi
    run_inner() {
        # Bash 3.2 with nounset requires guarding an empty array expansion.
        run_isolated "${inner_env[@]}" "$@" ${pin_args[@]+"${pin_args[@]}"}
    }

    if run_inner "$SCRIPT_PATH" mock --mcp-stdio --bin-dir "$BIN_DIR" --timeout 30 \
        >"$happy_log" 2>&1; then
        happy_rc=0
    else
        happy_rc=$?
    fi

    if run_inner "$SCRIPT_PATH" mock --bin-dir "$BIN_DIR" --timeout 30 --negative-control \
        >"$negative_log" 2>&1; then
        negative_rc=0
    else
        negative_rc=$?
    fi

    if run_inner "$SCRIPT_PATH" mock --mcp-stdio --mcp-negative-control --bin-dir "$BIN_DIR" --timeout 30 \
        >"$mcp_negative_log" 2>&1; then
        mcp_negative_rc=0
    else
        mcp_negative_rc=$?
    fi

    # Regression for the old false-PASS: an outer environment that asks the
    # fixture to leak outside the scan root must be ignored, because the inner
    # child never inherits those variables.
    rm -f "$isolation_leak"
    if run_inner \
        "EMO_VERIFY_NEGATIVE_CONTROL=1" "EMO_VERIFY_LEAK_PATH=$isolation_leak" \
        "$SCRIPT_PATH" mock --bin-dir "$BIN_DIR" --timeout 30 \
        >"$isolation_log" 2>&1; then
        isolation_rc=0
    else
        isolation_rc=$?
    fi

    if grep -aEq 'EMO-VERIFY-(in|out)-[0-9]+-[[:xdigit:]]{16}' "$happy_log" "$mcp_negative_log"; then
        die "$EXIT_LEAK" "self-test MCP stdio evidence contained a message body"
    fi
    # Exit codes are passed through, except where the self-test itself detects a
    # semantic violation (unexpected success / missing required strings).
    if [ "$happy_rc" -ne 0 ]; then
        sed -n '1,200p' "$happy_log" >&2
        printf '[%s] FAIL self-test happy path failed with exit %s\n' "$(timestamp_utc)" "$happy_rc" >&2
        exit "$happy_rc"
    fi
    grep -q -F "VERIFY PASS channel=mock mode=mock" "$happy_log" || {
        sed -n '1,200p' "$happy_log" >&2
        die "$EXIT_DRIFT" "self-test happy path did not print VERIFY PASS with mode=mock"
    }
    grep -q -F "phase=mcp-stdio result=PASS" "$happy_log" ||
        die "$EXIT_DRIFT" "self-test happy path did not verify cross-entry metadata"
    if [ "$mcp_negative_rc" -ne "$EXIT_DRIFT" ] ||
        ! grep -q -F "phase=mcp-stdio result=FAIL reason=envelope-mismatch" "$mcp_negative_log" ||
        grep -q -E 'phase=reply |VERIFY PASS' "$mcp_negative_log"; then
        die "$EXIT_DRIFT" "self-test MCP negative control did not reject the mismatch before the reply"
    fi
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

    # Regression for S4. A probe alone cannot distinguish the old
    # `env -i NAME=value` launcher from the current one: both deliver the value
    # through the child's environment, and the child's own argv is clean either
    # way. A PATH shim for `env` observes the wrapper's argv, where the old
    # mechanism leaks the value. The self-test runs both mechanisms and
    # requires the old one to leak (proving the shim can see the failure mode)
    # and the current one never to spawn `env` at all.
    local probe_value probe_hash probe_log probe_rc probe_out
    probe_value="EMO-VERIFY-probe-$(random_hex 12)"
    probe_hash=$(sha256_hex "$probe_value")
    probe_log="$WORK/selftest/env-wrapper.log"
    local shim_dir shim_old_log shim_new_log old_out old_rc
    shim_dir="$WORK/selftest/argv-shim"
    shim_old_log="$WORK/selftest/argv-old.log"
    shim_new_log="$WORK/selftest/argv-new.log"
    mkdir -p "$shim_dir"
    cat >"$shim_dir/env" <<'SHIM'
#!/usr/bin/env bash
# Test-only shim: record this process's argv, then delegate to the real env.
{ printf 'begin\n'; printf '%s\n' "$0" "$@"; printf 'end\n'; } >>"${EMO_VERIFY_ARGV_LOG:?}"
exec /usr/bin/env "$@"
SHIM
    chmod +x "$shim_dir/env"
    rm -f "$shim_old_log" "$shim_new_log"

    local probe_script
    probe_script='
        value=${EMO_VERIFY_PROBE_VALUE:-}
        if [ -n "$value" ]; then printf "env_present=1\n"; else printf "env_present=0\n"; fi
        hash=$(printf "%s" "$value" | sha256sum 2>/dev/null | awk "{print \$1}")
        [ -n "$hash" ] || hash=$(printf "%s" "$value" | shasum -a 256 2>/dev/null | awk "{print \$1}")
        printf "env_hash=%s\n" "$hash"
        argv_hit=0
        for arg in "$@"; do case "$arg" in *"$value"*) argv_hit=1 ;; esac; done
        case "$0" in *"$value"*) argv_hit=1 ;; esac
        psv=$(ps -o args= -p $$ 2>/dev/null || true)
        case "$psv" in *"$value"*) argv_hit=1 ;; esac
        printf "argv_hit=%s\n" "$argv_hit"
        printf "arg0=%s\n" "$0"
        printf "argc=%s\n" "$#"
    '

    # Positive control: the old mechanism, resolved through PATH, must put the
    # value in the env shim's argv. The probe's own view stays clean, which is
    # exactly why the shim (not the probe) is the regression detector.
    old_rc=0
    old_out=$(EMO_VERIFY_ARGV_LOG="$shim_old_log" PATH="$shim_dir:$PATH" \
        env -i "PATH=$shim_dir:$PATH" "EMO_VERIFY_PROBE_VALUE=$probe_value" \
        /bin/sh -c "$probe_script" probe 2>/dev/null) || old_rc=$?
    if [ "$old_rc" -ne 0 ] ||
        ! printf '%s\n' "$old_out" | grep -q '^env_present=1$' ||
        ! printf '%s\n' "$old_out" | grep -q '^argv_hit=0$' ||
        ! grep -q -F "$probe_value" "$shim_old_log"; then
        printf 'old-style control output:\n%s\n' "$old_out" >&2
        die "$EXIT_DRIFT" "env-wrapper: the old env -i control did not leak into the shim's argv, so the shim cannot detect the failure mode"
    fi

    # Current mechanism: no env(1) process is spawned, so the shim records
    # nothing, while the probe still receives the value through the environment.
    probe_rc=0
    probe_out=$(run_isolated \
        "HOME=$selftest_home" "PATH=$shim_dir:$PATH" "TMPDIR=${TMPDIR:-/tmp}" "LANG=${LANG:-C}" \
        "EMO_VERIFY_ARGV_LOG=$shim_new_log" \
        "EMO_VERIFY_PROBE_VALUE=$probe_value" \
        /bin/sh -c "$probe_script" probe 2>"$probe_log") || probe_rc=$?
    if [ "$probe_rc" -ne 0 ]; then
        sed -n '1,50p' "$probe_log" >&2
        printf '[%s] FAIL env-wrapper probe exited %s\n' "$(timestamp_utc)" "$probe_rc" >&2
        exit "$probe_rc"
    fi
    if ! printf '%s\n' "$probe_out" | grep -q '^env_present=1$' ||
        ! printf '%s\n' "$probe_out" | grep -q "^env_hash=$probe_hash$" ||
        ! printf '%s\n' "$probe_out" | grep -q '^argv_hit=0$' ||
        ! printf '%s\n' "$probe_out" | grep -q '^arg0=probe$' ||
        ! printf '%s\n' "$probe_out" | grep -q '^argc=0$'; then
        printf '%s\n' "$probe_out" | sed -n '1,20p' >&2
        die "$EXIT_DRIFT" "env-wrapper: credential-like value did not arrive via the environment only"
    fi
    if [ -e "$shim_new_log" ]; then
        sed -n '1,20p' "$shim_new_log" >&2 2>/dev/null || true
        if grep -q -F "$probe_value" "$shim_new_log" 2>/dev/null; then
            die "$EXIT_DRIFT" "env-wrapper: a wrapper's argv recorded the synthetic credential value"
        fi
        die "$EXIT_DRIFT" "env-wrapper: the launcher spawned an env wrapper; export in-shell and exec instead"
    fi

    # Loopback case: the real emo CLI drives a synthetic in-process service over
    # a Unix socket. This proves send -> receive -> reply against the real
    # client with no platform, no real credentials, and no network.
    require_command python3 ||
        die "$EXIT_BINARY" "self-test loopback requires python3"
    local loopback_log loopback_rc
    loopback_log="$WORK/selftest/loopback.log"
    loopback_rc=0
    if run_inner "$SCRIPT_PATH" discord --loopback --bin-dir "$BIN_DIR" --timeout 30 \
        >"$loopback_log" 2>&1; then
        loopback_rc=0
    else
        loopback_rc=$?
    fi
    if [ "$loopback_rc" -ne 0 ]; then
        sed -n '1,200p' "$loopback_log" >&2
        printf '[%s] FAIL self-test loopback exited %s\n' "$(timestamp_utc)" "$loopback_rc" >&2
        exit "$loopback_rc"
    fi
    grep -q -E "phase=daemon-channel-connect .*mode=loopback" "$loopback_log" || {
        sed -n '1,200p' "$loopback_log" >&2
        die "$EXIT_DRIFT" "self-test loopback connect line was not tagged mode=loopback"
    }
    grep -q -E "VERIFY PASS channel=discord mode=loopback" "$loopback_log" || {
        sed -n '1,200p' "$loopback_log" >&2
        die "$EXIT_DRIFT" "self-test loopback did not print VERIFY PASS mode=loopback"
    }
    grep -q -F "phase=loopback-receipt" "$loopback_log" || {
        sed -n '1,200p' "$loopback_log" >&2
        die "$EXIT_DRIFT" "self-test loopback did not verify the synthetic receipt"
    }
    grep -q -F "credential_in_argv=false" "$loopback_log" || {
        sed -n '1,200p' "$loopback_log" >&2
        die "$EXIT_DRIFT" "self-test loopback did not report a clean synthetic argv"
    }

    # New channels must fail closed and name only the missing variables when no
    # credentials exist. The inner environment is credential-free by
    # construction, so this needs no real tokens and no network.
    local cred_channel cred_target cred_log cred_rc cred_var
    for cred_channel in discord telegram slack; do
        case "$cred_channel" in
            discord) cred_target="channel:123456789012345678" ; cred_var="EMO_DISCORD_BOT_TOKEN" ;;
            telegram) cred_target="chat:1" ; cred_var="EMO_TELEGRAM_BOT_TOKEN" ;;
            slack) cred_target="channel:C1" ; cred_var="EMO_SLACK_APP_TOKEN EMO_SLACK_BOT_TOKEN" ;;
        esac
        cred_log="$WORK/selftest/credentials-$cred_channel.log"
        cred_rc=0
        if run_inner "$SCRIPT_PATH" "$cred_channel" --target "$cred_target" \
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

    # Bash 3.2 with nounset expands an empty array as an unbound variable, so a
    # channel with no required variables must still expand to zero words. This
    # asserts the guarded expansion directly, so the check does not depend on
    # the runner's bash version: Linux CI ships bash 5, where the unguarded
    # form would silently succeed and hide the regression.
    local empty_guard_rc
    empty_guard_rc=0
    (
        set -euo pipefail
        empty_arr=()
        # The guarded form must yield zero words for an empty array...
        guarded=$(printf '%s' ${empty_arr[@]+"${empty_arr[@]}"})
        [ -z "$guarded" ] || exit 1
        # ...and must still yield every element for a populated one, including
        # an element that contains a space.
        filled=(one "two three")
        guarded=$(printf '%s|' ${filled[@]+"${filled[@]}"})
        [ "$guarded" = "one|two three|" ] || exit 1
    ) >/dev/null 2>&1 || empty_guard_rc=$?
    if [ "$empty_guard_rc" -ne 0 ]; then
        printf '[%s] FAIL self-test empty-array expansion is not bash 3.2 safe\n' \
            "$(timestamp_utc)" >&2
        exit "$EXIT_DRIFT"
    fi
    evidence "suite=selftest" "case=empty-array-expansion" "result=PASS" \
        "empty=zero-words" "populated=all-elements" "bash=3.2-safe"



    evidence "suite=selftest" "case=happy-path" "result=PASS" "exit=0" "mcp_stdio=verified"
    if [ -n "$BUILT_BIN_DIR" ]; then
        evidence "suite=selftest" "case=binary-selection" "result=PASS" "source=pinned-cargo-artifacts"
    fi
    evidence "suite=selftest" "case=mcp-negative-control" "result=PASS" "exit=$EXIT_DRIFT" "reply=not-run"
    evidence "suite=selftest" "case=negative-control" "result=PASS" "exit=$EXIT_LEAK" "leak=detected"
    evidence "suite=selftest" "case=env-isolation" "result=PASS" "exit=0" "outer_leak_ignored=1"
    evidence "suite=selftest" "case=env-wrapper" "result=PASS" "exit=0" \
        "env=present" "argv=clean" "wrapper=none" "old_style=leak-detected"
    evidence "suite=selftest" "case=loopback" "channel=discord" "result=PASS" "exit=0" \
        "mode=loopback" "platform=not-contacted"
    printf '[%s] SELFTEST PASS\n' "$(timestamp_utc)"
}

# Run an emo client with a constructed environment: all inherited exported
# variables are removed, then only the fixed base allowlist is exported. No
# credential value passes through a wrapper's argv: the value lives only in this
# shell's memory and the child's environment. CALLERS must use this in a
# command substitution or through `run_isolated`, because the final step is
# `exec`.
child() {
    run_constructed "${BASE_ENV[@]}" "$@"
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
    # The synthetic loopback branch writes a digest-only receipt here; it must
    # not contain either marker either.
    scan_tree "$WORK/loopback" "$INBOUND_MARKER" "$REPLY_MARKER"
    files=$((files + SCAN_FILE_COUNT))
    add_scan_results
    scan_text "diagnostics:emo-doctor" "$DOCTOR_OUT" "$INBOUND_MARKER" "$REPLY_MARKER"
    add_scan_results
    SCAN_FILES_THIS_PASS="$files"
}

# A timeout is a retry budget, never a precondition for the first probe.
# Zero means one immediate probe (no sleep); a dead daemon is not a timeout.
wait_for_probe() {
    local retries=$((10#$1)) probe=$2 deadline=$((SECONDS + 10#$1))
    while :; do
        kill -0 "$DAEMON_PID" 2>/dev/null || return 2
        "$probe" && return 0
        # The counter also bounds retries if the clock stalls or goes backwards.
        (( retries > 0 && SECONDS < deadline )) || return 1
        sleep 1 || return 1
        retries=$((retries - 1))
        (( SECONDS <= deadline )) || return 1
    done
}

probe_daemon() {
    local out
    [ -S "$EMO_HOME/run/emo.sock" ] && [ -f "$EMO_HOME/run/capability" ] || return 1
    out=$(run_doctor 2>"$DIAG/doctor.err") || return 1
    DOCTOR_OUT="$out"
}

probe_connected() {
    local out
    out=$(run_doctor 2>"$DIAG/doctor.err") || return 1
    DOCTOR_OUT="$out"
    printf '%s' "$out" | grep -Eq "^[[:space:]]+${CHANNEL_ID}:[[:space:]]+connected=true"
}

probe_inbound() {
    local json message_id
    json=$(child "$EMO_CLI" --home "$EMO_HOME" \
        recv --conversation "$TARGET" --limit 100 --json 2>/dev/null) || return 1
    message_id=$(printf '%s\n' "$json" |
        jq -er --arg marker "$INBOUND_MARKER" --arg source "$CHANNEL_ID" \
            --arg target "$TARGET" --arg sender "$SENDER_HASH" --arg mode "$RUN_MODE" \
            -f "$SCRIPT_DIR/lib/verify-inbound.jq" 2>/dev/null) || return 1
    [ -n "$message_id" ] || return 1
    INBOUND_MESSAGE_ID="$message_id"
}

stop_real_daemon() {
    local waited=0
    run_isolated "${BASE_ENV[@]}" "$DAEMON_CLI" stop --home "$EMO_HOME" >/dev/null 2>"$DIAG/stop.err" || true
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
if [ "$CHANNEL" = wechat ] && [ "$LOOPBACK" -eq 0 ]; then
    die "$EXIT_USAGE" "phase=desktop-readiness result=BLOCKED: personal WeChat 4.2.1 desktop automation is not a message channel; the daemon does not load the macOS AX connector (its wechat provider is the official Tencent iLink adapter), so no desktop-status readiness state exists"
fi
if [ "$MCP_STDIO" -eq 1 ] && [ "$CHANNEL" != mock ]; then
    die "$EXIT_USAGE" "--mcp-stdio is only valid with the mock channel"
fi
if [ "$MCP_NEGATIVE_CONTROL" -eq 1 ] && [ "$MCP_STDIO" -ne 1 ]; then
    die "$EXIT_USAGE" "--mcp-negative-control requires --mcp-stdio"
fi
if [ "$NEGATIVE_CONTROL" -eq 1 ] && [ "$CHANNEL" != mock ]; then
    die "$EXIT_USAGE" "--negative-control is only valid with the mock channel"
fi
if [ "$LOOPBACK" -eq 1 ]; then
    [ "$NEGATIVE_CONTROL" -eq 0 ] ||
        die "$EXIT_USAGE" "--loopback and --negative-control are mutually exclusive"
    [ "$CHANNEL" != mock ] ||
        die "$EXIT_USAGE" "--loopback needs a real channel id, not mock"
    loopback_channel_supported "$CHANNEL" ||
        die "$EXIT_USAGE" "--loopback does not support channel: $CHANNEL"
fi

if [ "$CHANNEL" = mock ]; then
    CHANNEL_ID=fake
    TARGET="${TARGET:-verify-conversation}"
else
    CHANNEL_ID="$CHANNEL"
    if [ "$LOOPBACK" -eq 1 ]; then
        TARGET="${TARGET:-$(loopback_default_target "$CHANNEL")}"
    fi
    [ -n "$TARGET" ] ||
        die "$EXIT_USAGE" "missing --target or EMO_VERIFY_TARGET for channel $CHANNEL"
fi

# Evidence mode. A synthetic loopback PASS must never be readable as a real
# channel PASS, so every shared success line carries this tag.
if [ "$CHANNEL" = mock ]; then
    RUN_MODE=mock
elif [ "$LOOPBACK" -eq 1 ]; then
    RUN_MODE=loopback
else
    RUN_MODE=live
fi

if [ "$RUN_MODE" = live ]; then
    evidence "channel=$CHANNEL" "mode=live" "send=BLOCKED" "reason=no-independent-per-send-approval" \
        "peer_receipt=MISSING" "round_trip=UNVERIFIED"
    [ -z "${EMO_VERIFY_PEER_SEND_CMD:-}" ] ||
        die "$EXIT_USAGE" "phase=peer-hook result=BLOCKED: live peer commands are not supported"
fi
case "$RUN_MODE:$CHANNEL" in
    live:feishu|live:wecom)
        [[ -d "$PLUGIN_PACKAGE" && "$MANIFEST_SHA256" =~ ^[0-9a-f]{64}$ ]] ||
            die "$EXIT_USAGE" "phase=plugin result=BLOCKED: need local reviewed --plugin-package and trusted --manifest-sha256"
        ;;
    *) [ -z "$PLUGIN_PACKAGE$MANIFEST_SHA256" ] || die "$EXIT_USAGE" "plugin inputs require a live Feishu or WeCom observation" ;;
esac

# A reviewed manifest pins the executable. Reject wrong/unreviewed packages
# before install; recheck the private copy before enable (source may change).
reviewed_manifest() {
    local manifest=$1 digest
    [ -f "$manifest" ] && [ ! -L "$manifest" ] || return 1
    if require_command sha256sum; then
        digest=$(sha256sum <"$manifest") || return 1
    else
        digest=$(shasum -a 256 <"$manifest") || return 1
    fi
    [ "${digest%% *}" = "$MANIFEST_SHA256" ] &&
        jq -e --arg id "$CHANNEL_ID" '.id == $id and .plugin_type == "channel"' "$manifest" >/dev/null
}

prepare_plugin() {
    reviewed_manifest "$PLUGIN_PACKAGE/plugin.json" &&
        run_isolated "${PLUGIN_ENV[@]}" "$EMO_CLI" --home "$EMO_HOME" plugin install "$PLUGIN_PACKAGE" >/dev/null 2>&1 &&
        reviewed_manifest "$EMO_HOME/plugins/$CHANNEL_ID/plugin.json" &&
        run_isolated "${PLUGIN_ENV[@]}" "$EMO_CLI" --home "$EMO_HOME" plugin enable "$CHANNEL_ID" >/dev/null 2>&1
}

resolve_cli() {
    EMO_CLI=$(resolve_binary emo EMO_BIN "$BIN_DIR") ||
        die "$EXIT_BINARY" "emo binary not found; build with cargo build --workspace or set EMO_BIN/--bin-dir"
    EMO_CLI=$(absolute_path "$EMO_CLI")
}
FAKE_HOME="$WORK/home"
EMO_HOME="$FAKE_HOME/emo-home"
LOGS="$FAKE_HOME/logs"
DIAG="$WORK/diagnostics"
mkdir -p "$EMO_HOME" "$LOGS" "$DIAG" "$WORK/tmp"
if [ -n "$PLUGIN_PACKAGE" ]; then
    PLUGIN_ENV=("HOME=$FAKE_HOME" "EMO_HOME=$EMO_HOME" "PATH=$PATH" "TMPDIR=$WORK/tmp")
    resolve_cli
    prepare_plugin || die "$EXIT_USAGE" "phase=plugin result=BLOCKED: install, reviewed manifest identity, channel type or explicit enable failed"
    evidence "channel=$CHANNEL" "phase=plugin" "reviewed_digest=matched" "enabled=$CHANNEL_ID"
fi

COLLECTED_ENV=()
if [ "$LOOPBACK" -eq 1 ]; then
    # Synthetic-only: never read the operator's credentials. The fake service
    # receives exactly this channel's variable names with synthetic values.
    synthetic_channel_env ||
        die "$EXIT_USAGE" "could not build synthetic credentials for $CHANNEL"
    evidence "channel=$CHANNEL" "phase=credentials" "result=PASS" "source=synthetic-loopback"
else
    missing=""
    for name in $(channel_required_vars "$CHANNEL"); do
        if ! var_nonempty "$name"; then
            missing="$missing $name"
        fi
    done
    if [ "$CHANNEL" = wechat ]; then
        [ "$(uname -s)" = Darwin ] ||
            die "$EXIT_CREDENTIALS" "phase=credentials result=FAIL: wechat desktop requires macOS"
    fi
    if [ -n "$missing" ]; then
        evidence "channel=$CHANNEL" "phase=credentials" "result=FAIL" "missing=\"$missing\""
        die "$EXIT_CREDENTIALS" "phase=credentials result=FAIL: set${missing} (values are never printed)"
    fi
    if [ "$CHANNEL" = wechat ]; then
        # The daemon's `wechat` provider is the official Tencent iLink adapter, so
        # the personal WeChat channel has no desktop credentials to check. The
        # deprecated EMO_WECHAT_DESKTOP* variables are not daemon configuration:
        # setting EMO_WECHAT_DESKTOP=1 makes the iLink config reader fail, which
        # aborts daemon startup. The live path already stopped earlier at the
        # desktop-readiness block, and the loopback path uses synthetic values.
        evidence "channel=$CHANNEL" "phase=credentials" "result=PASS" \
            "required=none" "reason=no_desktop_credentials_for_wechat"
    fi
    if [ "$CHANNEL" != mock ]; then
        IFS=' ' read -r -a channel_var_names <<<"$(channel_env_vars "$CHANNEL")"
        collect_env "${channel_var_names[@]}"
    fi
    evidence "channel=$CHANNEL" "phase=credentials" "result=PASS" \
        "required=\"$(channel_required_vars "$CHANNEL")\""
fi

EMO_CLI=$(resolve_verifier_bin emo EMO_BIN) ||
    die "$EXIT_BINARY" "emo binary not found; build with cargo build --workspace or set EMO_BIN/--bin-dir"

if [ "$CHANNEL" = mock ]; then
    FIXTURE_CLI=$(resolve_verifier_bin emo-verify-fixture EMO_VERIFY_FIXTURE_BIN) ||
        die "$EXIT_BINARY" "emo-verify-fixture not found; build with: cargo build -p emo-testkit --bin emo-verify-fixture"
    if [ "$MCP_STDIO" -eq 1 ]; then
        require_command python3 || die "$EXIT_BINARY" "--mcp-stdio requires python3"
        PYTHON=$(command -v python3)
        MCP_CLI=$(resolve_verifier_bin emo-mcp EMO_MCP_BIN) ||
            die "$EXIT_BINARY" "emo-mcp binary not found; build with: cargo build -p emo-mcp --bin emo-mcp"
    fi
    DAEMON_ENV_BIN="$WORK/absent-emo-daemon"
elif [ "$LOOPBACK" -eq 1 ]; then
    require_command python3 ||
        die "$EXIT_BINARY" "python3 is required for --loopback (loopback fake daemon service)"
    PYTHON=$(command -v python3)
    LOOPBACK_DAEMON="$SCRIPT_DIR/lib/loopback-daemon.py"
    [ -f "$LOOPBACK_DAEMON" ] ||
        die "$EXIT_BINARY" "loopback fake daemon is missing: $LOOPBACK_DAEMON"
    DAEMON_ENV_BIN="$WORK/absent-emo-daemon"
else
    DAEMON_CLI=$(resolve_binary emo-daemon EMO_DAEMON_BIN "$BIN_DIR") ||
        die "$EXIT_BINARY" "emo-daemon binary not found; build with cargo build --workspace or set EMO_DAEMON_BIN/--bin-dir"
    DAEMON_CLI=$(absolute_path "$DAEMON_CLI")
    # A read racing with daemon exit must never launch a replacement connector.
    DAEMON_ENV_BIN="$WORK/absent-emo-daemon"
fi

case "$RUN_MODE" in
    mock) SENDER_HASH=$(sha256_hex fake-sender) ;;
    loopback) SENDER_HASH=$(sha256_hex loopback-peer) ;;
    live)
        [[ "$SENDER_HASH" =~ ^[0-9a-f]{64}$ ]] || die "$EXIT_USAGE" "need trusted --sender-hash for a live observation"
        if [ -t 0 ]; then
            [ "$NON_INTERACTIVE" -eq 0 ] || die "$EXIT_USAGE" "non-interactive observation needs a marker on stdin"
            printf 'Enter the independently coordinated test marker (input hidden): ' >&2
        fi
        IFS= read -rs INBOUND_MARKER && [[ "$INBOUND_MARKER" =~ ^EMO-VERIFY-in-[0-9a-f]{32}$ ]] ||
            die "$EXIT_USAGE" "expected one canonical test marker line on stdin"
        ;;
esac

# The fixed allowlist every child receives. The launcher first removes every
# inherited exported variable, then exports only what this script adds, so
# credentials, Harness path overrides, and EMO_VERIFY_* variables cannot be
# inherited. Unlike `env -i NAME=value`, no value is ever placed in a process
# argv: it exists only in this shell's memory and the child's environment.
BASE_ENV=(
    "HOME=$FAKE_HOME"
    "EMO_HOME=$EMO_HOME"
    "EMO_DAEMON_BIN=$DAEMON_ENV_BIN"
    "TMPDIR=$WORK/tmp"
    "PATH=$PATH"
    "LANG=${LANG:-C}"
)

[ "$RUN_MODE" = live ] || INBOUND_MARKER=$(make_marker in)
REPLY_MARKER=$(make_marker out) # Also a never-sent canary for live artifact scans.
start_scan_totals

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
    run_constructed "${BASE_ENV[@]}" "${FIXTURE_ENV[@]}" "$FIXTURE_CLI" --home "$EMO_HOME" \
        >"$LOGS/fixture.log" 2>&1 &
    DAEMON_PID=$!
    evidence "channel=$CHANNEL" "phase=daemon-start" "mode=mock" "daemon=emo-verify-fixture" "home=$EMO_HOME"
elif [ "$LOOPBACK" -eq 1 ]; then
    mkdir -p "$WORK/loopback"
    # The fake service receives the synthetic credential names (not other
    # channels' names), the synthetic marker, and a receipt path. It never
    # contacts a platform and writes only hashes and names.
    LOOPBACK_ENV=(
        "EMO_VERIFY_LOOPBACK_CHANNEL=$CHANNEL_ID"
        "EMO_VERIFY_LOOPBACK_CONVERSATION=$TARGET"
        "EMO_VERIFY_LOOPBACK_MARKER=$INBOUND_MARKER"
        "EMO_VERIFY_LOOPBACK_MESSAGE_ID=loopback-inbound-1"
        "EMO_VERIFY_LOOPBACK_RECEIPT=$WORK/loopback/receipt.json"
        "EMO_VERIFY_LOOPBACK_REQUIRED=$(channel_required_vars "$CHANNEL" | tr '\n' ' ')"
        "EMO_VERIFY_LOOPBACK_FOREIGN=$(foreign_channel_vars "$CHANNEL" | tr '\n' ' ')"
    )
    # Bash 3.2 with nounset requires guarding an empty array expansion.
    # COLLECTED_ENV is empty for a channel with no required variables, such as
    # wechat now that the deprecated desktop credentials are gone.
    run_constructed "${BASE_ENV[@]}" ${COLLECTED_ENV[@]+"${COLLECTED_ENV[@]}"} \
        "${LOOPBACK_ENV[@]}" \
        "$PYTHON" "$LOOPBACK_DAEMON" run --home "$EMO_HOME" \
        >"$LOGS/daemon.log" 2>&1 &
    DAEMON_PID=$!
    evidence "channel=$CHANNEL" "phase=daemon-start" "mode=loopback" \
        "daemon=loopback-fake" "home=$EMO_HOME" "platform=not-contacted"
else
    # Bash 3.2 with nounset requires guarding an empty array expansion.
    run_constructed "${BASE_ENV[@]}" ${COLLECTED_ENV[@]+"${COLLECTED_ENV[@]}"} \
        "EMO_ALLOW_SEND=0" \
        "EMO_ALLOWED_CHANNELS=$CHANNEL_ID" \
        "EMO_ALLOWED_CONVERSATIONS=$TARGET" \
        "$DAEMON_CLI" run --home "$EMO_HOME" \
        > /dev/null 2>&1 < /dev/null &
    DAEMON_PID=$!
    evidence "channel=$CHANNEL" "phase=daemon-start" "mode=live" "daemon=emo-daemon" "home=$EMO_HOME"
fi

if ! wait_for_probe "$CONNECT_TIMEOUT" probe_daemon; then
    die "$EXIT_DAEMON" "phase=daemon-start result=FAIL: daemon did not become usable"
fi
printf '%s' "$DOCTOR_OUT" | grep -q -F "no message persistence: PASS" ||
    die "$EXIT_DAEMON" "phase=daemon-start result=FAIL: emo doctor did not confirm no message persistence"
evidence "channel=$CHANNEL" "phase=daemon-start" "result=PASS" "socket=$EMO_HOME/run/emo.sock"

if ! wait_for_probe "$CONNECT_TIMEOUT" probe_connected; then
    die "$EXIT_DAEMON" "phase=daemon-channel-connect channel=$CHANNEL_ID result=FAIL: channel did not report connected=true within ${CONNECT_TIMEOUT}s"
fi
evidence "channel=$CHANNEL" "phase=daemon-channel-connect" "result=PASS" "connected=true" "mode=$RUN_MODE"

if [ "$CHANNEL" = wechat ]; then
    # The daemon does not register the macOS AX connector: its `wechat`
    # provider is the official Tencent iLink adapter, which exposes no desktop
    # connector. `desktop-status` therefore resolves to desktop_not_found and
    # can never report a ready state. Skip the probe instead of waiting for an
    # impossible result, and record the block explicitly so this run never
    # presents itself as an AX readiness check.
    evidence "channel=$CHANNEL" "phase=desktop-readiness" "result=BLOCKED" \
        "reason=ax_connector_not_registered" "daemon_loader=emo-channel-wechat-ilink" \
        "supported_path=official-ilink"
fi

# --- confirm a fixture injection or independently coordinated observation ---

if [ "$CHANNEL" = mock ]; then
    evidence "channel=$CHANNEL" "phase=send-marker" "result=PASS" "source=fixture"
elif [ "$LOOPBACK" -eq 1 ]; then
    evidence "channel=$CHANNEL" "phase=send-marker" "result=PASS" \
        "source=loopback-daemon" "delivery=synthetic-in-memory"
else
    evidence "channel=$CHANNEL" "phase=observation" "result=WAITING" "mode=live"
fi

inbound_rc=0
wait_for_probe "$INBOUND_TIMEOUT" probe_inbound || inbound_rc=$?
if [ "$inbound_rc" -eq 2 ]; then
    die "$EXIT_DAEMON" "phase=receive result=FAIL: daemon exited before the inbound marker arrived"
fi
if [ "$inbound_rc" -ne 0 ]; then
    die "$EXIT_RECEIVE" "phase=receive result=TIMEOUT after ${INBOUND_TIMEOUT}s"
fi
evidence "channel=$CHANNEL" "phase=receive" "result=OBSERVED" "mode=$RUN_MODE"

# Only the mock fixture has this path. It makes no sends. Confirm the two
# entries agree before the existing explicit synthetic reply below.
if [ "$MCP_STDIO" -eq 1 ]; then
    if ! mcp_out=$(child "$PYTHON" -I "$SCRIPT_DIR/lib/verify-mcp-stdio.py" \
        "$EMO_CLI" "$MCP_CLI" "$TARGET" "$INBOUND_MESSAGE_ID" "$MCP_NEGATIVE_CONTROL" 2>/dev/null); then
        case "$mcp_out" in
            cli-read|cli-ids-only|cli-reference|mcp-timeout|mcp-framing|mcp-rpc|mcp-initialize|mcp-tool-list|mcp-read|envelope-mismatch|cli-body-leak|mcp-shutdown|socket-replaced) ;;
            *) mcp_out=invalid-response-or-process-error ;;
        esac
        die "$EXIT_DRIFT" "phase=mcp-stdio result=FAIL reason=$mcp_out"
    fi
    IFS=' ' read -r mcp_hash tool_count <<<"$mcp_out"
    [ "$mcp_hash" = "$(sha256_hex "$INBOUND_MARKER")" ] && [[ "$tool_count" =~ ^[0-9]+$ ]] ||
        die "$EXIT_DRIFT" "phase=mcp-stdio result=FAIL reason=invalid-mcp-evidence"
    evidence "channel=mock" "phase=mcp-stdio" "result=PASS" "mode=mock" \
        "protocol=2025-06-18" "tools=$tool_count" "inbound_sha256=$mcp_hash"
fi

# No live send call site: a target, marker, stdin or env flag is not approval.
if [ "$RUN_MODE" = mock ] || [ "$RUN_MODE" = loopback ]; then
    reply_out=$(child "$EMO_CLI" --home "$EMO_HOME" send \
        --channel "$CHANNEL_ID" --to "$TARGET" --text "$REPLY_MARKER" \
        --reply-to "$INBOUND_MESSAGE_ID" 2>"$DIAG/send.err") ||
        die "$EXIT_SEND" "phase=reply result=FAIL: synthetic send failed"
    REPLY_REF=$(printf '%s\n' "$reply_out" | jq -r '.message_id // empty')
    REPLY_SIZE=$(printf '%s\n' "$reply_out" | jq -r '.size // 0')
    [ -n "$REPLY_REF" ] ||
        die "$EXIT_SEND" "phase=reply result=FAIL: daemon did not return a SentRef"
    [ "$REPLY_SIZE" = "${#REPLY_MARKER}" ] ||
        die "$EXIT_DRIFT" "phase=reply result=FAIL: SentRef size mismatch"
    evidence "channel=$CHANNEL" "phase=reply" "result=PASS" "size=$REPLY_SIZE" "mode=$RUN_MODE"
fi
# --- scan live artifacts, stop cleanly, scan final artifacts -----------------

run_scans
evidence "channel=$CHANNEL" "phase=leak-scan-live" "files=$SCAN_FILES_THIS_PASS" "hits=$TOTAL_HITS"

if [ "$CHANNEL" = mock ] || [ "$LOOPBACK" -eq 1 ]; then
    stop_label=fixture
    [ "$LOOPBACK" -eq 1 ] && stop_label="loopback daemon"
    if stop_pid "$DAEMON_PID" 15; then
        :
    else
        DAEMON_PID=""
        die "$EXIT_STOP" "phase=stop result=FAIL: $stop_label did not stop cleanly"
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
elif [ "$LOOPBACK" -eq 1 ]; then
    # The receipt proves what the loopback service accepted: the exact reply
    # body hash/size, the reply-to link to the inbound message, that only this
    # channel's synthetic credential names arrived, and that its own argv holds
    # no credential value. It contains no marker and no credential value.
    [ -f "$WORK/loopback/receipt.json" ] ||
        die "$EXIT_DRIFT" "phase=loopback-receipt result=FAIL: loopback service did not write a receipt"
    expected_hash=$(sha256_hex "$REPLY_MARKER")
    inbound_hash=$(sha256_hex "$INBOUND_MARKER")
    jq -e --arg hash "$expected_hash" --arg inbound "$inbound_hash" \
        --arg channel "$CHANNEL_ID" --arg target "$TARGET" --arg reply "$INBOUND_MESSAGE_ID" \
        --argjson size "${#REPLY_MARKER}" '
        (.result == "accepted") and
        (.transport == "loopback") and
        (.channel == $channel) and
        (.conversation_id == $target) and
        (.reply_to == $reply) and
        (.inbound_message_id == $reply) and
        (.inbound_sha256 == $inbound) and
        (.body_sha256 == $hash) and
        (.body_size == $size) and
        (.env_required_present == true) and
        (.env_foreign_absent == true) and
        (.credential_in_argv == false)
    ' "$WORK/loopback/receipt.json" >/dev/null ||
        die "$EXIT_DRIFT" "phase=loopback-receipt result=FAIL: loopback receipt did not match the expected send/receive contract"
    evidence "channel=$CHANNEL" "phase=loopback-receipt" "result=PASS" \
        "body_hash=$expected_hash" "credential_in_argv=false" "platform=not-contacted"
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

if [ "$RUN_MODE" = live ]; then
    evidence "channel=$CHANNEL" "mode=live" "observation=MATCHED" "send=BLOCKED" \
        "peer_receipt=MISSING" "round_trip=UNVERIFIED"
else
    printf '[%s] VERIFY PASS channel=%s mode=%s message_id=%s files=%s hits=0\n' \
        "$(timestamp_utc)" "$CHANNEL" "$RUN_MODE" "$INBOUND_MESSAGE_ID" "$SCAN_FILES_THIS_PASS"
fi
