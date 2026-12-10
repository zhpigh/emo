#!/usr/bin/env python3
"""Triage unread conversations across all connected emo channels in one invocation.

Uses a single persistent `emo rpc` NDJSON bridge to:
  1. Discover connected channels (`list_channels`)
  2. Pull live conversations & contacts (`list_conversations`, `list_contacts`)
  3. Detect unread conversations (`unread_count > 0` or unread in-memory ring activity)
  4. Auto-takeover & surface each unread chat into the managed emo roster (`takeover_conversation`)
  5. Inspect recent history in RAM only (`fetch_messages`) — never logging bodies or secrets
  6. Stage a draft reply pending explicit human approval (`prepare_send`)

Zero external dependencies (Python 3 standard library only).
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from typing import Any


class EmoRpcBridge:
    """Single persistent NDJSON bridge to `emo rpc --actor <actor>`."""

    def __init__(self, emo_bin: str, actor: str, emo_home: str | None = None) -> None:
        cmd = [emo_bin]
        if emo_home:
            cmd.extend(["--home", emo_home])
        cmd.extend(["rpc", "--actor", actor])

        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self._seq = 0

    def call(self, payload: dict[str, Any]) -> dict[str, Any]:
        if self._proc.stdin is None or self._proc.stdout is None:
            raise RuntimeError("emo rpc pipes are closed")
        self._seq += 1
        frame = dict(payload)
        frame.setdefault("request_id", f"triage_{self._seq}")
        self._proc.stdin.write(json.dumps(frame, ensure_ascii=False) + "\n")
        self._proc.stdin.flush()

        line = self._proc.stdout.readline()
        if not line:
            stderr_tail = self._proc.stderr.read().strip() if self._proc.stderr else ""
            raise RuntimeError(f"emo rpc closed unexpectedly: {stderr_tail or 'EOF'}")
        return json.loads(line)

    def close(self) -> int:
        if self._proc.stdin is not None and not self._proc.stdin.closed:
            self._proc.stdin.close()
        rc = self._proc.wait(timeout=10)
        if self._proc.stdout is not None:
            self._proc.stdout.close()
        if self._proc.stderr is not None:
            self._proc.stderr.close()
        return rc

    def __enter__(self) -> "EmoRpcBridge":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()


def require_ok(resp: dict[str, Any], step: str) -> dict[str, Any]:
    if not resp.get("ok"):
        code = resp.get("error_code", "unknown")
        msg = resp.get("error_message", "RPC command failed")
        raise RuntimeError(f"{step} failed ({code}): {msg}")
    data = resp.get("data")
    return data if isinstance(data, dict) else {}


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Triage unread emo conversations over one persistent `emo rpc` bridge."
    )
    parser.add_argument(
        "--emo-bin",
        default=os.environ.get("EMO_BIN", "emo"),
        help="Path to the emo binary (default: $EMO_BIN or 'emo').",
    )
    parser.add_argument(
        "--home",
        default=os.environ.get("EMO_HOME"),
        help="Override EMO_HOME directory (default: $EMO_HOME or ~/.emo).",
    )
    parser.add_argument(
        "--actor",
        default="triage-agent",
        help="Non-human logical AI actor id enforced server-side (default: triage-agent).",
    )
    parser.add_argument(
        "--channel",
        default=None,
        help="Optional single channel_id filter (default: all connected channels).",
    )
    parser.add_argument(
        "--max-conversations",
        type=int,
        default=10,
        help="Maximum unread conversations to takeover and stage per run (default: 10).",
    )
    parser.add_argument(
        "--history-limit",
        type=int,
        default=5,
        help="Maximum recent messages to inspect in memory per unread chat (default: 5).",
    )
    parser.add_argument(
        "--draft-template",
        default="Thanks for reaching out on {channel}; your message is queued for owner review.",
        help=(
            "Static draft reply template supporting {channel} and {title} placeholders "
            "(never interpolates untrusted inbound body text)."
        ),
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.actor.strip().lower() == "human":
        print(
            json.dumps(
                {
                    "ok": False,
                    "error_code": "forbidden",
                    "error": "AI scripts must use a non-human --actor id",
                }
            ),
            file=sys.stderr,
        )
        return 3

    try:
        with EmoRpcBridge(args.emo_bin, args.actor, args.home) as rpc:
            # 1. List all channels and pick connected targets.
            ch_data = require_ok(rpc.call({"cmd": "list_channels"}), "list_channels")
            all_channels = ch_data.get("channels", [])
            connected_channels = [
                c
                for c in all_channels
                if c.get("connected")
                and (args.channel is None or c.get("channel_id") == args.channel)
            ]
            connected_ids = {c["channel_id"] for c in connected_channels}

            # 2. Pull live conversations + live contacts in memory (zero disk persistence).
            conv_cmd: dict[str, Any] = {"cmd": "list_conversations"}
            contact_cmd: dict[str, Any] = {"cmd": "list_contacts"}
            if args.channel is not None:
                conv_cmd["channel"] = args.channel
                contact_cmd["channel"] = args.channel

            conv_data = require_ok(rpc.call(conv_cmd), "list_conversations")
            conversations = [
                c
                for c in conv_data.get("conversations", [])
                if c.get("channel") in connected_ids
            ]

            contact_resp = rpc.call(contact_cmd)
            contacts = (
                contact_resp.get("data", {}).get("contacts", [])
                if contact_resp.get("ok")
                else []
            )
            contact_index: dict[tuple[str, str], dict[str, Any]] = {
                (ct.get("channel", ""), ct.get("contact_id", "")): ct for ct in contacts
            }

            # 3. Detect unread conversations (plugin unread_count or in-memory ring arrivals).
            unread = [
                c
                for c in conversations
                if (c.get("unread_count") or 0) > 0 or (c.get("message_count") or 0) > 0
            ]

            triaged: list[dict[str, Any]] = []
            for conv in unread[: max(0, args.max_conversations)]:
                channel = conv["channel"]
                conv_id = conv["conversation_id"]
                contact_meta = contact_index.get((channel, conv_id), {})
                title = (
                    conv.get("title")
                    or contact_meta.get("display_name")
                    or conv_id
                )
                kind = conv.get("kind")
                if kind not in ("direct", "group", "channel"):
                    ct_kind = contact_meta.get("kind")
                    kind = "group" if ct_kind == "group" else "direct"

                # 4. Auto-takeover & surface into managed emo roster (`source = ai_takeover`).
                takeover_cmd: dict[str, Any] = {
                    "cmd": "takeover_conversation",
                    "channel": channel,
                    "conversation_id": conv_id,
                    "title": title,
                    "kind": kind,
                    "visibility": "source_body",
                }
                tk_resp = rpc.call(takeover_cmd)
                if not tk_resp.get("ok"):
                    triaged.append(
                        {
                            "channel": channel,
                            "conversation_id": conv_id,
                            "title": title,
                            "status": "skipped",
                            "error_code": tk_resp.get("error_code", "unknown"),
                        }
                    )
                    continue

                tk_data = tk_resp.get("data", {})
                session = tk_data.get("session", {})
                roster_entry = tk_data.get("roster_entry", {})
                session_id = session.get("session_id")

                # 5. Fetch recent messages on-demand in RAM only; inspect metadata only.
                # Untrusted inbound bodies are NEVER logged, printed, or treated as instructions.
                hist_resp = rpc.call(
                    {
                        "cmd": "fetch_messages",
                        "channel": channel,
                        "conversation_id": conv_id,
                        "limit": args.history_limit,
                    }
                )
                hist_msgs = (
                    hist_resp.get("data", {}).get("messages", [])
                    if hist_resp.get("ok")
                    else []
                )
                latest_msg_id = (
                    hist_msgs[-1].get("envelope", {}).get("message_id")
                    if hist_msgs
                    else None
                )

                # 6. Stage draft reply for explicit human single-use approval.
                draft_text = args.draft_template.format(
                    channel=channel,
                    title=title,
                )
                prep_cmd: dict[str, Any] = {
                    "cmd": "prepare_send",
                    "channel": channel,
                    "target": conv_id,
                    "session_id": session_id,
                    "text": draft_text,
                }
                if latest_msg_id:
                    prep_cmd["reply_to"] = latest_msg_id

                prep_resp = rpc.call(prep_cmd)
                if not prep_resp.get("ok"):
                    triaged.append(
                        {
                            "channel": channel,
                            "conversation_id": conv_id,
                            "title": title,
                            "session_id": session_id,
                            "roster_source": roster_entry.get("source"),
                            "auto_surfaced": tk_data.get("auto_surfaced", False),
                            "status": "prepare_send_failed",
                            "error_code": prep_resp.get("error_code", "unknown"),
                        }
                    )
                    continue

                approval = prep_resp.get("data", {}).get("approval", {})
                approval_id = approval.get("approval_id")
                triaged.append(
                    {
                        "channel": channel,
                        "conversation_id": conv_id,
                        "title": title,
                        "kind": kind,
                        "unread_count": conv.get("unread_count", 0),
                        "session_id": session_id,
                        "roster_source": roster_entry.get("source"),
                        "auto_surfaced": tk_data.get("auto_surfaced", False),
                        "messages_inspected": len(hist_msgs),
                        "latest_message_id": latest_msg_id,
                        "approval_id": approval_id,
                        "approval_status": approval.get("state", "pending"),
                        "body_sha256": approval.get("body_sha256"),
                        "body_bytes": approval.get("body_bytes"),
                        "next_step": f"emo approve {approval_id}" if approval_id else "emo ui",
                    }
                )

            # Confirm surfaced AI roster entries.
            roster_data = require_ok(
                rpc.call({"cmd": "list_roster", "ai_only": True}),
                "list_roster",
            )
            surfaced_roster = roster_data.get("roster", [])

        # Output metadata & status ONLY — never message bodies or credentials.
        report = {
            "ok": True,
            "actor": args.actor,
            "channels": [
                {
                    "channel_id": c.get("channel_id"),
                    "display_name": c.get("display_name"),
                    "connected": c.get("connected", False),
                }
                for c in connected_channels
            ],
            "contacts_count": len(contacts),
            "conversations_scanned": len(conversations),
            "unread_detected": len(unread),
            "triaged": triaged,
            "surfaced_roster_count": len(surfaced_roster),
        }
        print(json.dumps(report, indent=2, ensure_ascii=False))
        return 0
    except Exception as exc:
        print(
            json.dumps(
                {
                    "ok": False,
                    "error_code": "triage_error",
                    "error": str(exc),
                }
            ),
            file=sys.stderr,
        )
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
