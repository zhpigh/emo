#!/usr/bin/env bash
# Stage targeted outbound messages to multiple specific recipients/groups in ONE
# persistent Unix-socket `emo batch` call using `$steps.*` and `$prev.*`
# interpolation, followed by a metadata-only human approval summary.
#
# Portable across macOS /bin/bash (3.2) and bash 5.x; zero non-POSIX dependencies
# beyond `emo` and standard `awk`. Never writes message bodies to temp files or logs.

set -euo pipefail

EMO_BIN="${EMO_BIN:-emo}"
EMO_HOME_ARG="${EMO_HOME:-}"
ACTOR="batch-agent"
CHANNEL=""
MESSAGE=""
MESSAGE_STDIN=0
TARGETS=()

usage() {
    cat >&2 <<'EOF'
Usage: batch_multi_target.sh [OPTIONS]

Stage targeted outbound drafts to multiple recipients/groups in one `emo batch`
Unix-socket call with `$steps.*` interpolation and print a human approval summary.

Options:
  --emo-bin <path>       Path to emo binary (default: $EMO_BIN or "emo")
  --home <path>          Override EMO_HOME (default: $EMO_HOME)
  --actor <id>           Non-human AI actor id (default: batch-agent)
  --channel <id>         Channel id (default: auto-resolved via $steps.0.channels.0.channel_id)
  --target <id>          Recipient/group conversation_id (repeatable; if omitted, resolves
                         the first two live contacts/groups via $steps.1.contacts.* )
  --message <text>       Draft text to stage (for sensitive text prefer --message-stdin)
  --message-stdin        Read draft text from stdin (keeps body out of argv/history)
  -h, --help             Show this help
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --emo-bin)
            [ $# -ge 2 ] || { printf '%s\n' "missing value for --emo-bin" >&2; exit 2; }
            EMO_BIN="$2"
            shift 2
            ;;
        --home)
            [ $# -ge 2 ] || { printf '%s\n' "missing value for --home" >&2; exit 2; }
            EMO_HOME_ARG="$2"
            shift 2
            ;;
        --actor)
            [ $# -ge 2 ] || { printf '%s\n' "missing value for --actor" >&2; exit 2; }
            ACTOR="$2"
            shift 2
            ;;
        --channel)
            [ $# -ge 2 ] || { printf '%s\n' "missing value for --channel" >&2; exit 2; }
            CHANNEL="$2"
            shift 2
            ;;
        --target)
            [ $# -ge 2 ] || { printf '%s\n' "missing value for --target" >&2; exit 2; }
            TARGETS[${#TARGETS[@]}]="$2"
            shift 2
            ;;
        --message)
            [ $# -ge 2 ] || { printf '%s\n' "missing value for --message" >&2; exit 2; }
            MESSAGE="$2"
            shift 2
            ;;
        --message-stdin)
            MESSAGE_STDIN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'unknown option: %s\n' "$1" >&2
            usage
            exit 2
            ;;
    esac
done

if [ "$MESSAGE_STDIN" -eq 1 ]; then
    MESSAGE="$(cat)"
fi

if [ -z "$MESSAGE" ]; then
    MESSAGE="Status update: scheduled check-in ready for review."
fi

# Pure POSIX awk JSON string escaper (handles \, ", tabs, CR, LF; bash 3.2 safe).
json_escape() {
    printf '%s' "$1" | awk '
        BEGIN { ORS=""; first=1 }
        {
            if (!first) printf "\\n"
            first=0
            gsub(/\\/, "\\\\")
            gsub(/"/, "\\\"")
            gsub(/\r/, "\\r")
            gsub(/\t/, "\\t")
            printf "%s", $0
        }
    '
}

if [ -n "$CHANNEL" ]; then
    CHANNEL_EXPR="$(json_escape "$CHANNEL")"
else
    # Dynamically resolve the first connected channel from step 0.
    CHANNEL_EXPR='$steps.0.channels.0.channel_id'
fi

ESCAPED_MSG="$(json_escape "$MESSAGE")"
TARGET_COUNT="${#TARGETS[@]}"

# Build the JSON array of batch steps strictly in memory (zero temp files).
BATCH_STEPS='['
BATCH_STEPS="${BATCH_STEPS}"'{"cmd":"list_channels"}'
BATCH_STEPS="${BATCH_STEPS}"',{"cmd":"list_contacts","channel":"'"${CHANNEL_EXPR}"'"}'

if [ "$TARGET_COUNT" -eq 0 ]; then
    # Default mode: interpolate two discovered targets (e.g. 1 friend + 1 group)
    # directly from step 1 (`list_contacts`) using `$steps.1.contacts.<idx>.*`.
    # Step 2: takeover contact 0 -> Step 3: stage draft using `$prev.session.*`
    BATCH_STEPS="${BATCH_STEPS}"',{"cmd":"takeover_conversation","channel":"'"${CHANNEL_EXPR}"'","conversation_id":"$steps.1.contacts.0.contact_id","title":"$steps.1.contacts.0.display_name","visibility":"source_body"}'
    BATCH_STEPS="${BATCH_STEPS}"',{"cmd":"prepare_send","channel":"'"${CHANNEL_EXPR}"'","target":"$steps.2.session.conversation_id","session_id":"$prev.session.session_id","text":"'"${ESCAPED_MSG}"'"}'
    # Step 4: takeover contact 1 -> Step 5: stage draft using `$prev.session.*`
    BATCH_STEPS="${BATCH_STEPS}"',{"cmd":"takeover_conversation","channel":"'"${CHANNEL_EXPR}"'","conversation_id":"$steps.1.contacts.1.contact_id","title":"$steps.1.contacts.1.display_name","visibility":"source_body"}'
    BATCH_STEPS="${BATCH_STEPS}"',{"cmd":"prepare_send","channel":"'"${CHANNEL_EXPR}"'","target":"$steps.4.session.conversation_id","session_id":"$prev.session.session_id","text":"'"${ESCAPED_MSG}"'"}'
else
    STEP_IDX=2
    i=0
    while [ "$i" -lt "$TARGET_COUNT" ]; do
        TARGET_ESC="$(json_escape "${TARGETS[$i]}")"
        TAKEOVER_STEP="$STEP_IDX"
        BATCH_STEPS="${BATCH_STEPS}"',{"cmd":"takeover_conversation","channel":"'"${CHANNEL_EXPR}"'","conversation_id":"'"${TARGET_ESC}"'","visibility":"source_body"}'
        BATCH_STEPS="${BATCH_STEPS}"',{"cmd":"prepare_send","channel":"'"${CHANNEL_EXPR}"'","target":"$steps.'"${TAKEOVER_STEP}"'.session.conversation_id","session_id":"$prev.session.session_id","text":"'"${ESCAPED_MSG}"'"}'
        STEP_IDX=$((STEP_IDX + 2))
        i=$((i + 1))
    done
fi

# Final step: retrieve metadata-only pending approval queue summary.
BATCH_STEPS="${BATCH_STEPS}"',{"cmd":"list_approvals","pending_only":true}'
BATCH_STEPS="${BATCH_STEPS}"']'

# Execute all steps over ONE persistent Unix-socket connection.
if [ -n "$EMO_HOME_ARG" ]; then
    REPORT="$(printf '%s\n' "$BATCH_STEPS" | "$EMO_BIN" --home "$EMO_HOME_ARG" batch --actor "$ACTOR")"
else
    REPORT="$(printf '%s\n' "$BATCH_STEPS" | "$EMO_BIN" batch --actor "$ACTOR")"
fi

# Emit the machine-readable JSON report to stdout.
printf '%s\n' "$REPORT"

# Emit a concise, metadata-only Human Approval Summary to stderr (no message bodies).
printf '\n=== Human Approval Summary (metadata only; run emo approve <id> or emo ui) ===\n' >&2
printf '%s\n' "$REPORT" | awk '
    /"cmd": "prepare_send"/ { in_prep = 1; in_appr = 0; appr = ""; ch = ""; tgt = ""; sha = ""; next }
    in_prep && /"approval": *\{/ { in_appr = 1; next }
    in_appr && /"approval_id":/ {
        val = $0
        sub(/^.*"approval_id": *"/, "", val)
        sub(/".*$/, "", val)
        appr = val
    }
    in_appr && /"channel":/ {
        val = $0
        sub(/^.*"channel": *"/, "", val)
        sub(/".*$/, "", val)
        ch = val
    }
    in_appr && /"target":/ {
        val = $0
        sub(/^.*"target": *"/, "", val)
        sub(/".*$/, "", val)
        tgt = val
    }
    in_appr && /"body_sha256":/ {
        val = $0
        sub(/^.*"body_sha256": *"/, "", val)
        sub(/".*$/, "", val)
        sha = val
    }
    in_appr && /^[[:space:]]*\}/ {
        if (appr != "") {
            printf "  [pending] %s -> %s:%s (sha256=%s) | approve: emo approve %s\n", appr, ch, tgt, substr(sha, 1, 12), appr
        }
        in_appr = 0
        in_prep = 0
    }
' >&2
