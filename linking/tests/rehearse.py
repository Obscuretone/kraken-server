"""Exercise the shipping commands in private temporary profiles. No real account or browser."""
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import pty
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time


KIT = Path(__file__).resolve().parents[1]
BIN = Path(sys.argv[1]).resolve()
BASE = [sys.executable, "-B", str(KIT / "kraken-link"), "--binaries", str(BIN)]

# This test process only answers initialization and empty catalog queries.
PROVIDER = """#!/usr/bin/env python3
import sys, json
for packet in sys.stdin:
    command = json.loads(packet)
    if "id" not in command:
        continue
    method = command.get("method")
    result = {"initialize": {"userAgent": "offline rehearsal"},
              "account/read": {"account": None},
              "accountSession/list": {"sessions": []}}.get(method, {"data": [], "nextCursor": None})
    print(json.dumps({"id": command["id"], "result": result}), flush=True)
"""


def check(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def unused_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def command(*args, deny=None):
    result = subprocess.run(BASE + list(map(str, args)), text=True, capture_output=True, timeout=45)
    if deny:
        check(result.returncode != 0 and deny in result.stderr, f"Expected refusal for {args[0]}")
    else:
        check(result.returncode == 0, f"{args[0]} failed. " + result.stderr.strip())
    return result.stdout


def picker(profile, keys, expected_status):
    # Exercise the same terminal confirmation used for both lost devices and chat assignments.
    master, slave = pty.openpty()
    try:
        with subprocess.Popen([*BASE, "disown", str(profile)], stdin=slave, stdout=slave,
                              stderr=subprocess.PIPE, text=True) as child:
            try:
                os.write(master, keys)
                _, error = child.communicate(timeout=15)
            except BaseException:
                child.kill()
                child.wait()
                raise
            check(child.returncode == expected_status, "Interactive disown failed. " + error.strip())
            if expected_status:
                check("Cancelled" in error, "Incorrect refusal from the device picker")
    finally:
        os.close(master)
        os.close(slave)


@contextlib.contextmanager
def service(port, *args):
    with tempfile.TemporaryFile(mode="w+") as log:
        proc = subprocess.Popen(BASE + list(map(str, args)), stderr=log, stdout=log, stdin=subprocess.DEVNULL)
        try:
            for _ in range(200):
                if proc.poll() is not None:
                    log.seek(0)
                    raise RuntimeError(f"{args[0]} stopped during startup. " + log.read(1000))
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=.2):
                        break
                except OSError:
                    time.sleep(.05)
            else:
                raise RuntimeError(f"{args[0]} did not listen on loopback")
            yield
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=10)


def exercise(root):
    os.chdir(root)
    os.environ.clear()
    os.environ.update(HOME=str(root), CODEX_HOME=str(root / ".codex"),
                      CLAUDE_CONFIG_DIR=str(root / ".claude"), PYTHONDONTWRITEBYTECODE="1",
                      PATH=str(Path(sys.executable).parent) + ":/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin")
    for name in ("workspace", ".codex", ".claude"):
        (root / name).mkdir(mode=0o700)
    provider = root / "offline-provider"
    provider.write_text(PROVIDER)
    provider.chmod(0o700)
    owner, link, gateway = root / "owner", root / "joined", root / "gateway"
    invitation = root / "invitation"
    port = unused_port()
    command("init", owner, "--workspace", root / "workspace", "--bind", "0.0.0.0", deny="wildcard")
    command("init", root / "workspace/config", "--workspace", root / "workspace", deny="outside")
    output = command("init", owner, "--workspace", root / "workspace", "--port", port)
    pin = re.search(r"SHA-256\s+([a-f0-9]{64})", output).group(1)
    command("init", owner, "--workspace", root / "workspace", deny="already exists")
    check(json.loads((owner / "owner.json").read_text())["device_only"], "Legacy access enabled")
    check(pin in command("fingerprint", owner), "The fingerprint changed")
    print("PASS  Private owner, device-only mode and conservative bind settings", flush=True)
    with service(port, "serve", owner, "--codex", provider, "--claude", "/usr/bin/false"):
        code_out = command("invite", owner, "Rehearsal gateway", "--file", invitation)
        check("kraken1:" not in code_out, "Private code escaped into terminal output")
        check(invitation.stat().st_mode & 0o077 == 0, "Invitation permissions are too open")
        command("inspect", "--pin", pin, "--file", invitation)
        command("join", link, "--pin", "0" * 64, "--file", invitation, deny="Fingerprint mismatch")
        check(not link.exists(), "Pin mismatch left a link behind")
        command("join", link, "--pin", pin, "--file", invitation)
        command("join", root / "replay", "--pin", pin, "--file", invitation, deny="Kraken stopped")
        rows = json.loads(command("devices", owner))
        device = json.loads((link / "profile.json").read_text())["device"]
        check(len(rows) == 1 and rows[0]["id"] == device and rows[0]["state"] == "approved",
              "The owner did not register exactly one link")
        print("PASS  Pinned TLS link, wrong fingerprint refused and one-use code enforced", flush=True)
        bad_code = root / "unused"
        command("invite", owner, "Cancelled link", "--file", bad_code)
        pending = next(row for row in json.loads(command("devices", owner)) if row["state"] == "invited")
        command("disown", owner, pending["id"])
        command("join", root / "cancelled", "--pin", pin, "--file", bad_code, deny="Kraken stopped")
        gateway_port = unused_port()
        base = ["gateway-init", gateway, "--subject", "preview-owner", "--port", gateway_port,
                "--project", "studio", "Studio", link, "--origin"]
        command(*base, "http://example.test", deny="HTTPS")
        command(*base, "https://gateway.example.test")
        with service(gateway_port, "gateway", gateway):
            connection = http.client.HTTPConnection("127.0.0.1", gateway_port, timeout=5)
            connection.request("GET", "/healthz")
            response = connection.getresponse()
            check(response.status == 200 and response.read().strip() == b"ok", "Gateway readiness failed")
            connection.close()
            print("PASS  Gateway started on loopback with the paired workspace and a private proxy key", flush=True)
            phone = hashlib.sha256(secrets.token_hex(32).encode()).hexdigest()[:32]
            command("approve", gateway, phone, "Test iPhone")
            picker(gateway, b"\n", 1)
            picker(gateway, b"1\nno\n", 1)
            check(json.loads(command("devices", gateway))[0]["state"] == "approved", "Cancellation disowned a device")
            picker(gateway, b"1\nDISOWN\n", 0)
            command("approve", gateway, phone, "Test iPhone", deny="Revoked")
            check(json.loads(command("devices", gateway))[0]["state"] == "revoked", "Revocation missing")
        command("disown", owner, device)
        check(all(row["state"] == "revoked" for row in json.loads(command("devices", owner))),
              "Not all disposable grants were revoked")
        print("PASS  Hosted approval, lost-device revocation and unused invitation cancellation", flush=True)
    for file in root.rglob("*"):
        if file.is_file() and file.name in {"profile.json", "proxy.key", "owner.key", "nginx-proxy-key.conf"}:
            check(file.stat().st_mode & 0o077 == 0, "Private state has unsafe permissions")


if __name__ == "__main__":
    try:
        os.umask(0o077)
        with tempfile.TemporaryDirectory(prefix="k-link-", dir="/tmp") as scratch:
            exercise(Path(scratch).resolve())
        print("PASS  Temporary services stopped and profiles removed. No live sign-in or physical phone was tested.")
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"Rehearsal failed. {error}")
