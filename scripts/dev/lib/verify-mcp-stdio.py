#!/usr/bin/env python3
"""Read-only MCP/CLI comparison for the verifier's running mock fixture."""
import hashlib
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import time


class ProbeFailure(Exception):
    """Only static phase labels may be printed on failure."""


def require(condition, label):
    if not condition:
        raise ProbeFailure(label)


def verify(cli, mcp, conversation, message_id, negative_control):
    home = Path(os.environ["EMO_HOME"])
    socket = home / "run/emo.sock"
    before = socket.stat()
    result = subprocess.run(
        [cli, "--home", str(home), "recv", "--conversation", conversation, "--ids-only", "--json"],
        capture_output=True, timeout=10,
    )
    require(result.returncode == 0 and not result.stderr, "cli-read")
    page = json.loads(result.stdout)
    require(page["ok"] is True and page["data"]["kind"] == "message_references", "cli-ids-only")
    references = page["data"]["envelopes"]
    require(len(references) == 1 and references[0]["source"] == "fake"
            and references[0]["conversation_id"] == conversation
            and references[0]["message_id"] == message_id, "cli-reference")

    # Keep raw bodies and diagnostics in memory or discard them. Never print
    # child output, JSON parser exceptions, or a metadata diff on failure.
    with subprocess.Popen([mcp], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as child, selectors.DefaultSelector() as ready:
        ready.register(child.stdout, selectors.EVENT_READ)
        pending = bytearray()

        def request(method, params, request_id=None):
            packet = {"jsonrpc": "2.0", "method": method, "params": params}
            if request_id is not None:
                packet["id"] = request_id
            child.stdin.write(json.dumps(packet).encode() + b"\n")
            child.stdin.flush()
            if request_id is None:
                return None
            deadline = time.monotonic() + 10
            while b"\n" not in pending:
                remaining = deadline - time.monotonic()
                require(remaining > 0 and ready.select(remaining), "mcp-timeout")
                chunk = os.read(child.stdout.fileno(), 8192)
                require(chunk and len(pending) + len(chunk) <= 1024 * 1024, "mcp-framing")
                pending.extend(chunk)
            line, _, rest = pending.partition(b"\n")
            pending[:] = rest
            reply = json.loads(line)
            require(reply["jsonrpc"] == "2.0" and reply.get("id") == request_id
                    and "error" not in reply, "mcp-rpc")
            return reply["result"]

        try:
            protocol = "2025-06-18"
            init = request("initialize", {"protocolVersion": protocol, "capabilities": {},
                          "clientInfo": {"name": "emo-verify-channel", "version": "1"}}, 1)
            require(init["protocolVersion"] == protocol and init["serverInfo"]["name"] == "emo"
                    and "tools" in init["capabilities"], "mcp-initialize")
            request("notifications/initialized", {})
            tools = request("tools/list", {}, 2)["tools"]
            names = {tool["name"] for tool in tools}
            required_tools = {"list_channels", "list_conversations", "read_messages", "send_message",
                              "desktop_status", "list_desktop_conversations", "read_desktop_conversation"}
            require(required_tools <= names and len(names) == len(tools)
                    and all(tool["inputSchema"]["type"] == "object" for tool in tools), "mcp-tool-list")
            read = request("tools/call", {"name": "read_messages", "arguments": {
                "conversation_id": conversation, "limit": 1}}, 3)
            require(read["isError"] is False and read["content"][0]["type"] == "text", "mcp-read")
            messages = json.loads(read["content"][0]["text"])["messages"]
            expected = references[0]
            if negative_control == "1":
                # Keep the same IDs and alter a non-ID field. A check that just
                # compared message IDs would incorrectly accept this response.
                expected = dict(expected, size=expected["size"] + 1)
            require(len(messages) == 1 and messages[0]["envelope"] == expected, "envelope-mismatch")
            body = messages[0]["text"]
            require(isinstance(body, str) and body and body.encode() not in result.stdout, "cli-body-leak")
            child.stdin.close()
            require(child.wait(timeout=10) == 0 and not pending and not child.stdout.read()
                    and not child.stderr.read(), "mcp-shutdown")
        finally:
            if child.poll() is None:
                child.kill()

    after = socket.stat()
    require((before.st_dev, before.st_ino) == (after.st_dev, after.st_ino), "socket-replaced")
    return hashlib.sha256(body.encode()).hexdigest(), len(tools)


if __name__ == "__main__":
    try:
        digest, tool_count = verify(*sys.argv[1:])
    except ProbeFailure as exc:
        print(exc)
        sys.exit(1)
    except (OSError, ValueError, LookupError, TypeError, subprocess.SubprocessError):
        print("invalid-response-or-process-error")
        sys.exit(1)
    print(digest, tool_count)
