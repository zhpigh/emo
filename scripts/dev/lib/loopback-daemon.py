#!/usr/bin/env python3
"""Loopback fake daemon service for verify-channel.sh --loopback.

This is a synthetic test double for the resident emo daemon. It speaks the same
JSON-lines IPC over $EMO_HOME/run/emo.sock so the *real* `emo` client can drive
it, and it never opens a network connection, never reads a real credential, and
never writes a message body to disk. The only body it holds is the synthetic
inbound marker, in memory. The receipt it writes contains names, sizes, and
SHA-256 digests only.

Usage: loopback-daemon.py run --home <EMO_HOME>

Environment (all set by verify-channel.sh):
  EMO_VERIFY_LOOPBACK_CHANNEL       channel id the fake reports as connected
  EMO_VERIFY_LOOPBACK_CONVERSATION  synthetic conversation id
  EMO_VERIFY_LOOPBACK_MARKER        synthetic inbound marker (memory only)
  EMO_VERIFY_LOOPBACK_MESSAGE_ID    message id served to the client
  EMO_VERIFY_LOOPBACK_RECEIPT       receipt path (hashes/names only)
  EMO_VERIFY_LOOPBACK_REQUIRED      this channel's synthetic credential names
  EMO_VERIFY_LOOPBACK_FOREIGN       other channels' credential names (must be absent)
"""

import base64
import hashlib
import hmac
import json
import os
import secrets
import signal
import socket
import sqlite3
import sys
import threading
import time

PROTOCOL_VERSION = 1
DESKTOP_CONTRACT = "wechat_detection_only_v1"

# Exact emo-store schema. The daemon's doctor audits the task_facts column set
# and rejects any body/content/payload column, so the fake creates the same
# references-only table the real daemon would.
SCHEMA = """
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS task_facts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL,
    source TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    sender_hash TEXT NOT NULL,
    direction TEXT NOT NULL CHECK (direction IN ('inbound', 'outbound')),
    status TEXT NOT NULL CHECK (status IN ('received', 'sent', 'failed')),
    size INTEGER NOT NULL CHECK (size >= 0),
    kind TEXT NOT NULL CHECK (kind IN ('text', 'file', 'image', 'unsupported')),
    occurred_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS task_facts_conversation_idx
    ON task_facts(source, conversation_id, occurred_at);
"""


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def now_ms() -> int:
    return int(time.time() * 1000)


def private_dir(path: str) -> None:
    os.makedirs(path, mode=0o700, exist_ok=True)
    os.chmod(path, 0o700)


def private_write(path: str, data: str) -> None:
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC
    descriptor = os.open(path, flags, 0o600)
    try:
        os.write(descriptor, data.encode("utf-8"))
    finally:
        os.close(descriptor)
    os.chmod(path, 0o600)


def parse_home(argv) -> str:
    if len(argv) < 3 or argv[0] != "run":
        raise SystemExit("loopback-daemon.py: usage: run --home <EMO_HOME>")
    if argv[1] == "--home" and len(argv) >= 3:
        return os.path.abspath(argv[2])
    if argv[1].startswith("--home="):
        return os.path.abspath(argv[1].split("=", 1)[1])
    raise SystemExit("loopback-daemon.py: usage: run --home <EMO_HOME>")


class LoopbackDaemon:
    def __init__(self, home: str):
        self.root = home
        self.run_dir = os.path.join(home, "run")
        self.socket_path = os.path.join(self.run_dir, "emo.sock")
        self.capability_path = os.path.join(self.run_dir, "capability")
        self.database_path = os.path.join(home, "facts.db")

        self.channel = os.environ["EMO_VERIFY_LOOPBACK_CHANNEL"]
        self.conversation = os.environ["EMO_VERIFY_LOOPBACK_CONVERSATION"]
        self.marker = os.environ["EMO_VERIFY_LOOPBACK_MARKER"]
        self.message_id = os.environ.get(
            "EMO_VERIFY_LOOPBACK_MESSAGE_ID", "loopback-inbound-1"
        )
        self.receipt_path = os.environ.get("EMO_VERIFY_LOOPBACK_RECEIPT", "")
        self.required = os.environ.get("EMO_VERIFY_LOOPBACK_REQUIRED", "").split()
        self.foreign = os.environ.get("EMO_VERIFY_LOOPBACK_FOREIGN", "").split()

        self.started_ms = now_ms()
        self.token = secrets.token_hex(32)
        self.stop_event = threading.Event()
        self.listener = None
        self.bound = False

    # --- setup ---------------------------------------------------------

    def prepare(self) -> None:
        private_dir(self.root)
        private_dir(self.run_dir)
        self.create_database()
        private_write(self.capability_path, self.token)

    def create_database(self) -> None:
        private_write(self.database_path, "")
        connection = sqlite3.connect(self.database_path)
        try:
            connection.executescript(SCHEMA)
            connection.commit()
        finally:
            connection.close()
        os.chmod(self.database_path, 0o600)

    def bind(self) -> None:
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        listener.bind(self.socket_path)
        os.chmod(self.socket_path, 0o600)
        listener.listen(64)
        listener.settimeout(0.5)
        self.listener = listener
        self.bound = True

    # --- environment evidence ------------------------------------------

    def env_evidence(self) -> dict:
        present = {
            name: os.environ[name]
            for name in self.required
            if os.environ.get(name, "") != ""
        }
        argv_hit = any(
            value and any(value in argument for argument in sys.argv)
            for value in present.values()
        )
        return {
            "env_required_present": len(present) == len(self.required),
            "env_foreign_absent": all(name not in os.environ for name in self.foreign),
            "credential_in_argv": argv_hit,
            "env_hashes": {
                name: sha256_hex(value.encode("utf-8"))
                for name, value in present.items()
            },
        }

    # --- receipt -------------------------------------------------------

    def write_receipt(self, payload: dict) -> None:
        if not self.receipt_path:
            return
        parent = os.path.dirname(self.receipt_path)
        if parent:
            private_dir(parent)
        private_write(
            self.receipt_path,
            json.dumps(payload, sort_keys=True, separators=(",", ":")) + "\n",
        )

    # --- IPC -----------------------------------------------------------

    def inbound_view(self) -> dict:
        marker_bytes = self.marker.encode("utf-8")
        return {
            "envelope": {
                "source": self.channel,
                "conversation_id": self.conversation,
                "message_id": self.message_id,
                "timestamp": self.started_ms,
                "sender_hash": sha256_hex(b"loopback-peer"),
                "kind": "text",
                "size": len(marker_bytes),
                "reply_to": None,
                "mentions": [],
            },
            "text": self.marker,
        }

    @staticmethod
    def response(request_id, kind: str, **fields) -> dict:
        payload = {"id": request_id, "protocol": PROTOCOL_VERSION, "kind": kind}
        payload.update(fields)
        return payload

    def error(self, request_id, code: str, message: str) -> dict:
        return self.response(request_id, "error", code=code, message=message)

    def dispatch(self, request: dict) -> dict:
        request_id = request.get("id", 0)
        command = request.get("command", "")

        if command == "ping":
            return self.response(
                request_id, "pong", version="loopback", desktop_contract=DESKTOP_CONTRACT
            )
        if command == "status":
            size = len(self.marker.encode("utf-8"))
            return self.response(
                request_id,
                "status",
                started_unix_ms=self.started_ms,
                ring={
                    "messages": 1,
                    "bytes": size,
                    "max_messages": 1000,
                    "max_bytes": 8 * 1024 * 1024,
                    "ttl_seconds": 3600,
                },
                task_facts=0,
            )
        if command == "list_channels":
            return self.response(
                request_id,
                "channels",
                channels=[
                    {
                        "id": self.channel,
                        "display_name": self.channel,
                        "connected": True,
                        "can_send_text": True,
                        "can_send_file": False,
                        "can_download": False,
                    }
                ],
            )
        if command == "list_conversations":
            return self.response(
                request_id,
                "conversations",
                conversations=[
                    {
                        "source": self.channel,
                        "conversation_id": self.conversation,
                        "last_activity": self.started_ms,
                        "message_count": 1,
                    }
                ],
            )
        if command == "list_connections":
            return self.response(request_id, "connections", connections=[])
        if command == "connection_status":
            return self.error(
                request_id, "connection_not_found", "webhook connection is not configured"
            )
        if command == "read_messages":
            return self.dispatch_read(request_id, request)
        if command == "send_message":
            return self.dispatch_send(request_id, request)
        if command == "stop":
            self.stop_event.set()
            return self.response(request_id, "stopping")
        return self.error(request_id, "unsupported", "loopback daemon: unsupported command")

    def dispatch_read(self, request_id, request: dict) -> dict:
        conversation = request.get("conversation_id")
        after = request.get("after")
        limit = request.get("limit") or 50
        if conversation not in (None, self.conversation):
            return self.response(request_id, "messages", messages=[])
        if after == self.message_id or limit <= 0:
            return self.response(request_id, "messages", messages=[])
        return self.response(request_id, "messages", messages=[self.inbound_view()])

    def dispatch_send(self, request_id, request: dict) -> dict:
        channel = request.get("channel", "")
        conversation = request.get("conversation_id", "")
        reply_to = request.get("reply_to")
        try:
            body = base64.b64decode(request.get("body_base64", ""), validate=True)
        except Exception:
            body = b""

        reason = ""
        if channel != self.channel:
            reason = "channel_mismatch"
        elif conversation != self.conversation:
            reason = "conversation_mismatch"
        elif request.get("file_name") is not None:
            reason = "unexpected_file"
        elif not body:
            reason = "empty_body"
        elif reply_to != self.message_id:
            reason = "reply_to_mismatch"

        if reason:
            receipt = {
                "result": "rejected",
                "transport": "loopback",
                "reason": reason,
                "channel": channel,
                "conversation_id": conversation,
                "reply_to": reply_to,
                "body_sha256": sha256_hex(body) if body else None,
                "body_size": len(body),
            }
            receipt.update(self.env_evidence())
            self.write_receipt(receipt)
            return self.error(request_id, "send_failed", f"loopback send rejected: {reason}")

        sent_id = "loopback-sent-" + secrets.token_hex(6)
        receipt = {
            "result": "accepted",
            "transport": "loopback",
            "channel": channel,
            "conversation_id": conversation,
            "reply_to": reply_to,
            "inbound_message_id": self.message_id,
            "inbound_sha256": sha256_hex(self.marker.encode("utf-8")),
            "body_sha256": sha256_hex(body),
            "body_size": len(body),
            "sent_message_id": sent_id,
        }
        receipt.update(self.env_evidence())
        self.write_receipt(receipt)
        return self.response(
            request_id,
            "sent",
            sent={
                "channel": channel,
                "conversation_id": conversation,
                "message_id": sent_id,
                "timestamp": now_ms(),
                "size": len(body),
            },
        )

    def handle(self, connection: socket.socket) -> None:
        with connection:
            connection.settimeout(10)
            with connection.makefile("rb") as requests:
                while not self.stop_event.is_set():
                    try:
                        line = requests.readline(1024 * 1024)
                        if not line or not line.endswith(b"\n"):
                            return
                        try:
                            request = json.loads(line.decode("utf-8"))
                        except (ValueError, UnicodeError):
                            response = self.error(0, "bad_request", "invalid IPC request")
                        else:
                            request_id = request.get("id", 0)
                            authorized = (
                                request.get("protocol") == PROTOCOL_VERSION
                                and hmac.compare_digest(str(request.get("token", "")), self.token)
                            )
                            if authorized:
                                response = self.dispatch(request)
                            else:
                                response = self.error(
                                    request_id, "unauthorized", "invalid capability or protocol"
                                )
                        encoded = json.dumps(response, separators=(",", ":")).encode("utf-8")
                        connection.sendall(encoded + b"\n")
                    except OSError:
                        return

    def serve(self) -> None:
        while not self.stop_event.is_set():
            try:
                connection, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=self.handle, args=(connection,), daemon=True).start()

    def shutdown(self) -> None:
        self.stop_event.set()

    def close(self) -> None:
        self.stop_event.set()
        if self.listener is not None:
            try:
                self.listener.close()
            except OSError:
                pass
        if self.bound:
            try:
                os.unlink(self.socket_path)
            except OSError:
                pass


def main(argv) -> int:
    home = parse_home(argv)
    missing = [
        name
        for name in (
            "EMO_VERIFY_LOOPBACK_CHANNEL",
            "EMO_VERIFY_LOOPBACK_CONVERSATION",
            "EMO_VERIFY_LOOPBACK_MARKER",
        )
        if not os.environ.get(name)
    ]
    if missing:
        print(
            "loopback-daemon.py: missing environment: " + " ".join(missing),
            file=sys.stderr,
        )
        return 2

    daemon = LoopbackDaemon(home)
    signal.signal(signal.SIGTERM, lambda *_: daemon.shutdown())
    signal.signal(signal.SIGINT, lambda *_: daemon.shutdown())
    try:
        daemon.prepare()
        daemon.bind()
    except OSError as error:
        print(f"loopback-daemon.py: setup failed: {error.strerror}", file=sys.stderr)
        return 2
    print(
        f"loopback daemon ready channel={daemon.channel} pid={os.getpid()}",
        file=sys.stderr,
        flush=True,
    )
    try:
        daemon.serve()
    finally:
        daemon.close()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
