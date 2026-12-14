#!/usr/bin/env python3
"""Verify real PTYs on the owner and through a paired AppKit viewer."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import plistlib
import socket
import struct
import subprocess
import tempfile
import uuid

from fixtures.owner_process import no_process, request, run_fixture, start, wait, wait_paired
from fixtures.protobuf_pairing import prepare


class Terminal:
    def __init__(self, stack, socket_path, workspace, epoch, **overrides):
        self.socket = stack.enter_context(socket.socket(socket.AF_UNIX))
        self.socket.settimeout(6)
        self.socket.connect(str(socket_path))
        self.stream = stack.enter_context(self.socket.makefile("rb"))
        operation = dict(type="open_terminal", engine=epoch, workspace=str(workspace), rows=24, cols=80)
        self.socket.sendall(json.dumps({"version": 1, "operation": dict(operation, **overrides)}).encode() + b"\n")
        self.admission = json.loads(self.stream.readline())
        self.output = bytearray()

    def send(self, kind, data=b""):
        self.socket.sendall(struct.pack("!BH", kind, len(data)) + data)

    def input(self, text):
        self.send(1, text.encode())

    def expect(self, text):
        while text not in self.output:
            raw = self.stream.read(3)
            assert len(raw) == 3, self.output
            kind, length = struct.unpack("!BH", raw)
            chunk = self.stream.read(length)
            assert kind == 4, (kind, chunk, self.output)
            self.output.extend(chunk)
        self.output.clear()

    def close(self):
        if self.admission == {"type": "accepted"}:
            self.socket.shutdown(socket.SHUT_RDWR)
        self.stream.close()
        self.socket.close()


def verify(build, output, owner_only):
    fixtures = Path(__file__).resolve().parent
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kr-tty-")))
        workspace = root / "remote-workspace"
        workspace.mkdir()
        marker = workspace / "remote-terminal.txt"
        marker.write_text("REMOTE-OWNER-PTY-MARKER\n")
        socket_path = root / "owner.sock"
        link, _ = prepare(root / "pairing")
        env = {name: os.environ[name] for name in ("PATH", "TMPDIR", "LANG") if name in os.environ}
        owner = start(stack, [build / "kraken-server", "--workspace", workspace,
                              "--control-socket", socket_path, "--owner-link", root / "pairing/server.json",
                              "--codex", fixtures / "fake_server.py",
                              "--claude", "/usr/bin/false"], output / "owner.log",
                      cwd=root, env=dict(env, SHELL="/bin/sh", OPENAI_API_KEY="terminal-fixture-only"))
        wait_paired(owner, output / "owner.log")
        hello = request(socket_path, "owner_hello", workspace=str(workspace))
        epoch = hello["engine"]

        wrong = Terminal(stack, socket_path, root, epoch)
        assert wrong.admission == {"type": "wrong_workspace"}, wrong.admission
        wrong.close()
        invalid = Terminal(stack, socket_path, workspace, epoch, rows=0)
        assert invalid.admission == {"type": "invalid_request"}, invalid.admission
        invalid.close()
        stale = Terminal(stack, socket_path, workspace, "old-engine")
        assert stale.admission == {"type": "engine_changed"}, stale.admission
        stale.close()
        a = Terminal(stack, socket_path, workspace, epoch)
        b = Terminal(stack, socket_path, workspace, epoch)
        assert a.admission == b.admission == {"type": "accepted"}, (a.admission, b.admission)
        a.input("/bin/cat remote-terminal.txt; echo $$ > viewer-a.pid\r")
        a.expect(b"REMOTE-OWNER-PTY-MARKER\r\n")
        a_pid_file = workspace / "viewer-a.pid"
        wait(lambda: a_pid_file.exists() and a_pid_file.stat().st_size, owner, "first shell PID")
        a_pid = int(a_pid_file.read_text())
        b.send(2, struct.pack("!HH", 31, 93))
        b.input("echo $$ > viewer-b.pid; stty size; test -z \"$OPENAI_API_KEY\" && echo creds-stripped\r")
        b.expect(b"31 93\r\ncreds-stripped\r\n")
        b_pid = int((workspace / "viewer-b.pid").read_text())
        a.input("/bin/sh -c 'echo $$ > foreground.pid; exec /bin/sleep 60'\r")
        foreground_file = workspace / "foreground.pid"
        wait(foreground_file.exists, owner, "foreground test command")
        first_job = int(foreground_file.read_text())
        a.input("\x03")
        wait(lambda: no_process(first_job), owner, "terminal interrupt")
        a.input("/bin/sh -c 'echo $$ > disconnect-job.pid; exec /bin/sleep 60'\r")
        job_file = workspace / "disconnect-job.pid"
        wait(job_file.exists, owner, "foreground disconnect test command")
        second_job = int(job_file.read_text())

        submission = {"request_id": str(uuid.uuid4()), "workspace": str(workspace), "thread": "fixture-thread",
                      "text": "Keep this approval for the next viewer.", "model": None, "effort": None}
        receipt = request(socket_path, "submit", engine=epoch, submission=submission)
        assert receipt["type"] in ("pending", "accepted"), receipt
        def chat_running():
            view = request(socket_path, "inspect", engine=epoch, thread="fixture-thread", workspace=str(workspace))
            state = view.get("view", {})
            return state.get("running") and state.get("interaction") is not None
        wait(chat_running, owner, "independent chat turn")
        a.close()
        wait(lambda: no_process(a_pid) and no_process(second_job), owner, "disconnected shell and foreground job")
        b.send(3)
        b.input("echo viewer-b-still-running; stty size\r")
        b.expect(b"viewer-b-still-running\r\n31 93\r\n")
        assert chat_running()
        assert request(socket_path, "owner_hello", workspace=str(workspace)) == hello
        b.close()
        wait(lambda: no_process(b_pid), owner, "explicitly closed terminal")
        print("PASS: two local connections kept separate PTYs. Resize, interrupt and transport teardown passed while the chat stayed active.")

        if owner_only:
            return
        app = root / "Kraken Terminal Fixture.app"
        binary = app / "Contents/MacOS/kraken"
        binary.parent.mkdir(parents=True)
        (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleExecutable": "kraken", "CFBundleIdentifier": "com.kraken.paired-terminal-fixture",
            "CFBundleName": "Kraken Terminal Fixture", "CFBundlePackageType": "APPL",
        }))
        subprocess.run(["/bin/cp", "-c", build / "kraken", binary], check=True)
        subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
        sandbox = ["/usr/bin/sandbox-exec", "-p",
                   f'(version 1)(allow default)(deny file-read-data (subpath "{workspace}"))']
        denied = subprocess.run([*sandbox, "/bin/cat", marker], capture_output=True)
        assert denied.returncode != 0 and b"Operation not permitted" in denied.stderr
        def native_viewer(mode, image):
            return start(stack, [*sandbox, binary, "--remote-host", "fixture-owner", "--owner-link", link,
                                 "--workspace", workspace,
                                 "--snapshot", output / image], output / f"{mode}.log",
                         env=dict(env, CODEX_CLIENT_VISUAL_FIXTURE="1", CODEX_CLIENT_SNAPSHOT_VIEW=mode,
                                  CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark"))

        pid_file = workspace / "native-terminal.pid"
        remaining = Terminal(stack, socket_path, workspace, epoch)
        assert remaining.admission == {"type": "accepted"}, remaining.admission
        pid_file.unlink(missing_ok=True)
        viewer = native_viewer("paired-terminal-quit", "paired-terminal-close.png")
        assert viewer.wait(timeout=20) == 0, (output / "paired-terminal-quit.log").read_text()
        assert (output / "paired-terminal-close.png").is_file()
        wait(lambda: no_process(int(pid_file.read_text())), owner, "shell from normally closed viewer")
        remaining.input("echo remaining-terminal-alive\r")
        remaining.expect(b"\r\nremaining-terminal-alive\r\n")
        assert chat_running()
        remaining.close()
        print("PASS: normal AppKit quit reaped its PTY while a second viewer and the active chat continued.")

        pid_file.unlink()
        viewer = native_viewer("paired-terminal", "paired-terminal.png")
        wait((output / "paired-terminal.png").exists, viewer, "native remote terminal output")
        shell_pid = int(pid_file.read_text())
        # Drop the real paired connection by ending this disposable owner.
        owner.terminate()
        owner.wait(timeout=8)
        assert viewer.wait(timeout=16) == 0, (output / "paired-terminal.log").read_text()
        assert (output / "paired-terminal.disconnected.png").is_file()
        assert no_process(shell_pid)
        print("PASS: AppKit blocked stale terminal input after its paired owner went offline.")


if __name__ == "__main__":
    run_fixture(verify)
