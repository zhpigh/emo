#!/usr/bin/env python3
"""Dynamically discover and invoke a safe plugin-declared extension action.

Demonstrates emo's Layer-2 channel-agnostic plugin extensibility over a single
persistent `emo rpc` NDJSON bridge:
  1. Queries connected channels (`list_channels`)
  2. Discovers all plugin-declared unique extension actions (`list_plugin_actions`)
  3. Separates safe (`requires_approval: false`) actions from privileged
     (`requires_approval: true`) actions — never attempting to bypass approval
  4. Invokes a safe read-only / non-privileged action (`invoke_plugin_action`)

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
        frame.setdefault("request_id", f"ext_{self._seq}")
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


def build_default_params(input_schema: Any) -> dict[str, Any]:
    """Synthesize minimal safe parameters from a JSON Schema object without hardcoding channels."""
    if not isinstance(input_schema, dict):
        return {}
    props = input_schema.get("properties")
    if not isinstance(props, dict):
        return {}

    required = set(input_schema.get("required", []))
    params: dict[str, Any] = {}
    for key, spec in props.items():
        if not isinstance(spec, dict):
            continue
        # Populate required fields, or a single safe probe string when no required fields are set.
        if required and key not in required:
            continue
        prop_type = spec.get("type")
        if "default" in spec:
            params[key] = spec["default"]
        elif prop_type == "string":
            params[key] = "emo-cookbook-probe"
        elif prop_type == "integer":
            params[key] = 1
        elif prop_type == "number":
            params[key] = 1
        elif prop_type == "boolean":
            params[key] = False
        elif prop_type == "array":
            params[key] = []
        elif prop_type == "object":
            params[key] = {}
        if not required:
            # One representative property is enough for an optional probe.
            break
    return params


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Discover and invoke a safe read-only plugin extension action via `emo rpc`."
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
        default="ext-agent",
        help="Non-human logical AI actor id enforced server-side (default: ext-agent).",
    )
    parser.add_argument(
        "--channel",
        default=None,
        help="Optional channel_id filter for action discovery.",
    )
    parser.add_argument(
        "--action",
        default=None,
        help="Optional specific extension action name to invoke (must have requires_approval=false).",
    )
    parser.add_argument(
        "--params-json",
        default=None,
        help="Optional JSON object string passed as `params` to `invoke_plugin_action`.",
    )
    parser.add_argument(
        "--list-only",
        action="store_true",
        help="Discover and print declared actions without invoking any action.",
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

    explicit_params: dict[str, Any] | None = None
    if args.params_json is not None:
        try:
            parsed = json.loads(args.params_json)
            if not isinstance(parsed, dict):
                raise ValueError("--params-json must decode to a JSON object")
            explicit_params = parsed
        except Exception as exc:
            print(
                json.dumps(
                    {
                        "ok": False,
                        "error_code": "invalid_input",
                        "error": str(exc),
                    }
                ),
                file=sys.stderr,
            )
            return 2

    try:
        with EmoRpcBridge(args.emo_bin, args.actor, args.home) as rpc:
            # 1. Discover connected channels.
            ch_data = require_ok(rpc.call({"cmd": "list_channels"}), "list_channels")
            connected_channels = sorted(
                c["channel_id"]
                for c in ch_data.get("channels", [])
                if c.get("connected")
                and (args.channel is None or c.get("channel_id") == args.channel)
            )
            connected_set = set(connected_channels)

            # 2. Dynamically discover plugin-declared unique extension actions.
            list_cmd: dict[str, Any] = {"cmd": "list_plugin_actions"}
            if args.channel is not None:
                list_cmd["channel"] = args.channel
            actions_data = require_ok(rpc.call(list_cmd), "list_plugin_actions")
            discovered = actions_data.get("actions", [])

            safe_candidates: list[dict[str, Any]] = []
            skipped_privileged: list[dict[str, Any]] = []

            for spec in discovered:
                if spec.get("requires_approval", False):
                    skipped_privileged.append(
                        {
                            "channel": spec.get("channel"),
                            "name": spec.get("name"),
                            "reason": "requires_approval=true (human owner confirmation required)",
                        }
                    )
                elif spec.get("channel") in connected_set:
                    safe_candidates.append(spec)

            # 3. Select and invoke a safe non-privileged action (unless --list-only).
            invoked: dict[str, Any] | None = None
            if not args.list_only:
                selected: dict[str, Any] | None = None
                if args.action is not None:
                    for spec in discovered:
                        if spec.get("name") == args.action:
                            if spec.get("requires_approval", False):
                                raise PermissionError(
                                    f"action `{spec.get('channel')}.{args.action}` has requires_approval=true and cannot be invoked by an AI actor"
                                )
                            if spec.get("channel") not in connected_set:
                                raise RuntimeError(
                                    f"channel `{spec.get('channel')}` for action `{args.action}` is not connected"
                                )
                            selected = spec
                            break
                    if selected is None:
                        raise LookupError(f"extension action `{args.action}` was not found")
                elif safe_candidates:
                    selected = safe_candidates[0]

                if selected is not None:
                    call_params = (
                        explicit_params
                        if explicit_params is not None
                        else build_default_params(selected.get("input_schema"))
                    )
                    invoke_resp = require_ok(
                        rpc.call(
                            {
                                "cmd": "invoke_plugin_action",
                                "channel": selected["channel"],
                                "action": selected["name"],
                                "params": call_params,
                            }
                        ),
                        f"invoke_plugin_action({selected['channel']}.{selected['name']})",
                    )
                    invoked = {
                        "channel": invoke_resp.get("channel", selected["channel"]),
                        "action": invoke_resp.get("action", selected["name"]),
                        "params": call_params,
                        "data": invoke_resp.get("data"),
                    }

        report = {
            "ok": True,
            "actor": args.actor,
            "connected_channels": connected_channels,
            "discovered_actions": discovered,
            "skipped_privileged_actions": skipped_privileged,
            "invoked": invoked,
        }
        print(json.dumps(report, indent=2, ensure_ascii=False))
        return 0
    except PermissionError as exc:
        print(
            json.dumps(
                {
                    "ok": False,
                    "error_code": "forbidden",
                    "error": str(exc),
                }
            ),
            file=sys.stderr,
        )
        return 3
    except Exception as exc:
        print(
            json.dumps(
                {
                    "ok": False,
                    "error_code": "extension_action_error",
                    "error": str(exc),
                }
            ),
            file=sys.stderr,
        )
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
