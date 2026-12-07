#!/usr/bin/env python3
"""Offline verifier controls. No daemon binary, account, or network channel is used."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import shlex
import subprocess
import sys
import tempfile

DEV = Path(__file__).resolve().parent
VERIFY = DEV / "verify-channel.sh"
TARGET = "channel:123"
SENDER = hashlib.sha256(b"loopback-peer").hexdigest()


def require(condition, description):
    if not condition:
        raise SystemExit(f"FAIL live-observation control: {description}")


def matching_controls(env, marker):
    def matches(source="discord", target=TARGET, sender=SENDER, text=None,
                mentions=None, kind="text", mid="fixture-id", ok=True):
        row = {"envelope": {"source": source, "conversation_id": target,
                            "sender_hash": sender, "mentions": mentions or [],
                            "kind": kind, "message_id": mid},
               "text": marker if text is None else text}
        result = subprocess.run([
            "jq", "-er", "--arg", "marker", marker, "--arg", "source", expected,
            "--arg", "target", TARGET, "--arg", "sender", SENDER, "--arg", "mode", "live",
            "-f", DEV / "lib/verify-inbound.jq"], env=env, capture_output=True,
            input=json.dumps({"ok": ok, "data": {"kind": "messages", "messages": [row]}}).encode())
        require(not result.stderr, "jq predicate error")
        return result.returncode == 0 and result.stdout == b"observed\n"

    expected = "discord"
    require(matches(), "bare marker")
    for change in [dict(source="slack"), dict(sender="wrong"), dict(target="wrong"),
                   dict(kind="file"), dict(mid=None), dict(mid=""), dict(ok=False),
                   dict(text="prefix" + marker), dict(text=marker + "\n"),
                   dict(text="<@123> " + marker, mentions=["456"]),
                   dict(text="<@123>  " + marker, mentions=["123"])]:
        require(not matches(**change), "mismatched inbound must not match")
    for expected, prefix, mention in [("discord", "<@123>", "123"), ("slack", "<@U1>", "U1"),
                                      ("feishu", "@_user_1", "ou_synthetic")]:
        text = prefix + " " + marker
        require(matches(source=expected, text=text, mentions=[mention]), "canonical single mention")
        require(not matches(source=expected, text=text), "unsubstantiated mention")
        require(not matches(source=expected, text=text, mentions=[mention, mention]), "multiple mentions")


def main():
    cli = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="vco-", dir="/tmp") as td:
        root = Path(td)
        home = root / "empty-owner"
        home.mkdir()
        # The expected marker stays in memory. The fixture deterministically derives
        # it from a nonce, not an embedded/written body. No channel credentials pass in.
        nonce = secrets.token_hex(16)
        marker = "EMO-VERIFY-in-" + hashlib.sha256(nonce.encode()).hexdigest()[:32]
        env = {"PATH": os.environ["PATH"], "TMPDIR": td, "HOME": str(home),
               "EMO_BIN": str(cli), "EMO_VERIFY_CONNECT_TIMEOUT": "10"}
        matching_controls(env, marker)
        # Make every epoch query cross a second, without waiting or adjusting
        # the host clock. The old zero-timeout guard thus executes zero reads.
        shims = root / "shims"
        shims.mkdir()
        clock = shims / "date"
        ticks = shlex.quote(str(root / "ticks"))
        clock.write_text(f'''#!/bin/sh
if [ "$1" = +%s ]; then
    n=1000
    if [ -f {ticks} ]; then read -r n < {ticks}; fi
    n=$((n + 1)); printf '%s\\n' "$n" > {ticks}; printf '%s\\n' "$n"
else
    exec /bin/date "$@"
fi
''')
        clock.chmod(0o700)
        env["PATH"] = f"{shims}:{env['PATH']}"
        daemon = root / "daemon"
        service = DEV / "lib/loopback-daemon.py"
        # This stand-in for the daemon has only Unix-socket IPC, records every
        # send attempt and verifies the actual live launch policy on startup.
        daemon.write_text(f'''#!/usr/bin/env python3
import hashlib, os, runpy, signal, sys
from pathlib import Path
root = Path({td!r})
if sys.argv[1] == "stop":
    os.kill(int((root / "pid").read_text()), signal.SIGTERM)
    sys.exit(0)
(root / "started").touch()
if os.environ.get("EMO_ALLOW_SEND") != "0":
    sys.exit(2)
(root / "pid").write_text(str(os.getpid()))
os.environ.update(EMO_VERIFY_LOOPBACK_CHANNEL="discord", EMO_VERIFY_LOOPBACK_CONVERSATION={TARGET!r},
                  EMO_VERIFY_LOOPBACK_MARKER="EMO-VERIFY-in-" + hashlib.sha256({nonce!r}.encode()).hexdigest()[:32])
service = runpy.run_path({str(service)!r})
original_read = service["LoopbackDaemon"].dispatch_read
def counted_read(*args):
    with (root / "reads").open("a") as count:
        count.write("1\\n")
    return original_read(*args)
service["LoopbackDaemon"].dispatch_read = counted_read
def unexpected_send(*args):
    (root / "send-attempt").touch()
    raise RuntimeError("unexpected send")
service["LoopbackDaemon"].dispatch_send = unexpected_send
sys.exit(service["main"](sys.argv[1:]))
''')
        daemon.chmod(0o700)
        env["EMO_DAEMON_BIN"] = str(daemon)

        def verify(channel, options=(), extra=None, expected=0, fields=(), body=None, reads=0):
            (root / "reads").write_text("")
            result = subprocess.run([VERIFY, channel, "--target", TARGET, "--timeout", "0",
                                     "--non-interactive", "--sender-hash", SENDER, *options],
                                    env={**env, **(extra or {})}, capture_output=True, timeout=45,
                                    input=((marker if body is None else body) + "\n").encode())
            trace = result.stdout + result.stderr
            require(marker.encode() not in trace and b"VERIFY PASS" not in trace, "body or live PASS in trace")
            require(result.returncode == expected and all(field.encode() in trace for field in fields),
                    f"{channel}: expected exit {expected} and phases {fields}, got {result.returncode}")
            require((root / "reads").read_text().splitlines() == ["1"] * reads, "unexpected receive count")
            require(not (root / "hook").exists() and not (root / "send-attempt").exists(),
                    "unexpected hook or live dispatch")
            return result.stdout.splitlines()  # Never interpret stderr diagnostics as path data.

        creds = {"EMO_DISCORD_BOT_TOKEN": "synthetic-only"}
        verify("discord", extra={**creds, "EMO_VERIFY_PEER_SEND_CMD": "touch " + shlex.quote(td + "/hook")},
               expected=2, fields=("phase=peer-hook result=BLOCKED",))
        require(not (root / "hook").exists() and not (root / "started").exists(), "peer hook or daemon ran")
        observed = ("observation=MATCHED", "send=BLOCKED", "peer_receipt=MISSING", "round_trip=UNVERIFIED")
        verify("discord", extra=creds, fields=observed, reads=1)  # No approval at all.
        verify("discord", extra={**creds, "EMO_ALLOW_SEND": "1", "EMO_ALLOWED_CONVERSATIONS": "other"},
               body=marker + "\nyes, send to another target", fields=observed, reads=1)  # Not approval.
        verify("discord", extra=creds, body="EMO-VERIFY-in-" + "0" * 32, expected=5, fields=("TIMEOUT",), reads=1)
        print("PASS zero-timeout observation: epoch rollover, present/absent one read each, no send/hook")
        (root / "started").unlink()

        # Use the real CLI plugin manager but never provide plugin account vars.
        # Stopping at phase=credentials proves install + enable preceded account access.
        for channel in ("feishu", "wecom"):
            verify(channel, expected=2, fields=("phase=plugin result=BLOCKED",))
            package = root / channel
            exe = package / "bin" / f"emo-plugin-{channel}"
            exe.parent.mkdir(parents=True)
            exe.write_text("#!/bin/sh\ntouch " + shlex.quote(td + "/plugin-ran") + "\nexit 1\n")
            exe.chmod(0o700)
            template = DEV.parents[1] / "packaging" / "plugins" / channel / "plugin.json.in"
            manifest = package / "plugin.json"
            manifest.write_text(template.read_text().replace("@SHA256@", hashlib.sha256(exe.read_bytes()).hexdigest()))
            pin = hashlib.sha256(manifest.read_bytes()).hexdigest()
            opts = ["--plugin-package", str(package), "--manifest-sha256"]
            verify(channel, opts + ["f" * 64], expected=2, fields=("phase=plugin result=BLOCKED",))
            other = "wecom" if channel == "feishu" else "feishu"
            verify(other, opts + [pin], expected=2, fields=("phase=plugin result=BLOCKED",))
            lines = verify(channel, opts + [pin, "--keep"], expected=3,
                           fields=("phase=plugin reviewed_digest=matched", "phase=credentials result=FAIL"))
            paths = [line.partition(b"] kept workdir=")[2] for line in lines if b"] kept workdir=" in line]
            require(len(paths) == 1, "expected one retained directory on stdout")
            kept = Path(os.fsdecode(paths[0]))
            require(kept.parent == root and kept.is_dir(), "kept path inside isolated fixture root")
            plugins = kept / "home/emo-home/plugins"
            require([p.name for p in plugins.iterdir()] == [channel] and (plugins / channel / "enabled").is_file(),
                    "only selected plugin installed and enabled")
        require(not (root / "plugin-ran").exists() and not (root / "started").exists(), "preflight executed code")
        require(not list(home.iterdir()), "owner home modified")
        print("PASS offline live-observation controls: no send/hook, metadata matched, plugin preflight only")


if __name__ == "__main__":
    main()
