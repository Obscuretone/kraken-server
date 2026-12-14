#!/usr/bin/env python3
"""Verify real PTYs through the private SSH owner socket, including AppKit."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import plistlib
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid

from ssh_workspace import configure_ssh, no_process, request, ssh_master, start, wait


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


def verify(build, output):
    fixtures = Path(__file__).resolve().parent
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kr-tty-")))
        workspace = root / "remote-workspace"
        workspace.mkdir()
        marker = workspace / "remote-terminal.txt"
        marker.write_text("REMOTE-OWNER-PTY-MARKER\n")
        socket_path = root / "owner.sock"
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        configure_ssh(root, port)
        ssh_config = root / "terminal-ssh"
        ssh_config.write_text("\n".join(line for line in (root / "trusted").read_text().splitlines()
                                      if "LocalForward " not in line) + "\n")
        env = {name: os.environ[name] for name in ("PATH", "TMPDIR", "LANG") if name in os.environ}
        owner = start(stack, [build / "kraken-server", "--workspace", workspace,
                              "--control-socket", socket_path, "--codex", fixtures / "fake_server.py",
                              "--claude", "/usr/bin/false"], output / "owner.log",
                      cwd=root, env=dict(env, SHELL="/bin/sh", OPENAI_API_KEY="terminal-fixture-only"))
        wait(socket_path.exists, owner, "workspace owner")
        hello = request(socket_path, "owner_hello", workspace=str(workspace))
        epoch = hello["engine"]
        sshd = start(stack, ["/usr/sbin/sshd", "-D", "-e", "-f", root / "sshd"], output / "sshd.log")
        wait(lambda: "Server listening" in (output / "sshd.log").read_text(), sshd, "SSH server")

        def connect(name):
            peer = root / f"{name}.sock"
            client = start(stack, ["/usr/bin/ssh", "-N", "-T", "-F", ssh_config, "-L", f"{peer}:{socket_path}",
                                   "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
                                   "-o", "UpdateHostKeys=no", "-o", "ExitOnForwardFailure=yes",
                                   "-o", "StreamLocalBindMask=0177", "fixture-ssh"], output / f"{name}.log")
            wait(peer.exists, client, f"SSH forward {name}")
            return client, peer

        first_ssh, first = connect("first")
        _, second = connect("second")
        wrong = Terminal(stack, first, root, epoch)
        assert wrong.admission == {"type": "wrong_workspace"}, wrong.admission
        wrong.close()
        invalid = Terminal(stack, first, workspace, epoch, rows=0)
        assert invalid.admission == {"type": "invalid_request"}, invalid.admission
        invalid.close()
        stale = Terminal(stack, first, workspace, "old-engine")
        assert stale.admission == {"type": "engine_changed"}, stale.admission
        stale.close()
        a = Terminal(stack, first, workspace, epoch)
        b = Terminal(stack, second, workspace, epoch)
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
        receipt = request(second, "submit", engine=epoch, submission=submission)
        assert receipt["type"] in ("pending", "accepted"), receipt
        def chat_running():
            view = request(second, "inspect", engine=epoch, thread="fixture-thread", workspace=str(workspace))
            state = view.get("view", {})
            return state.get("running") and state.get("interaction") is not None
        wait(chat_running, owner, "independent chat turn")
        first_ssh.terminate()
        first_ssh.wait(timeout=4)
        wait(lambda: no_process(a_pid) and no_process(second_job), owner, "disconnected shell and foreground job")
        b.send(3)
        b.input("echo viewer-b-still-running; stty size\r")
        b.expect(b"viewer-b-still-running\r\n31 93\r\n")
        assert chat_running()
        assert request(second, "owner_hello", workspace=str(workspace)) == hello
        b.close()
        wait(lambda: no_process(b_pid), owner, "explicitly closed terminal")
        print("PASS: two SSH viewers kept separate PTYs. Resize, interrupt and transport teardown passed while the chat stayed active.")

        app = root / "Kraken Terminal Fixture.app"
        binary = app / "Contents/MacOS/kraken"
        binary.parent.mkdir(parents=True)
        (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleExecutable": "kraken", "CFBundleIdentifier": "com.kraken.ssh-terminal-fixture",
            "CFBundleName": "Kraken Terminal Fixture", "CFBundlePackageType": "APPL",
        }))
        subprocess.run(["/bin/cp", "-c", build / "kraken", binary], check=True)
        subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
        sandbox = ["/usr/bin/sandbox-exec", "-p",
                   f'(version 1)(allow default)(deny file-read-data (subpath "{workspace}"))']
        denied = subprocess.run([*sandbox, "/bin/cat", marker], capture_output=True)
        assert denied.returncode != 0 and b"Operation not permitted" in denied.stderr
        def native_viewer(mode, image):
            return start(stack, [*sandbox, binary, "--ssh-host", "fixture-ssh", "--ssh-config", ssh_config,
                                 "--workspace", workspace, "--owner-socket", socket_path,
                                 "--snapshot", output / image], output / f"{mode}.log",
                         env=dict(env, CODEX_CLIENT_VISUAL_FIXTURE="1", CODEX_CLIENT_SNAPSHOT_VIEW=mode,
                                  CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark"))

        viewer = native_viewer("ssh-terminal", "ssh-terminal.png")
        wait((output / "ssh-terminal.png").exists, viewer, "native remote Terminal output")
        pid_file = workspace / "native-terminal.pid"
        wait(pid_file.exists, viewer, "native viewer shell PID")
        shell_pid = int(pid_file.read_text())
        _, ssh, _ = wait(lambda: ssh_master(viewer, ssh_config), viewer, "native terminal SSH master")
        os.kill(ssh, signal.SIGTERM)
        assert viewer.wait(timeout=16) == 0, (output / "ssh-terminal.log").read_text()
        assert (output / "ssh-terminal.disconnected.png").is_file()
        wait(lambda: no_process(shell_pid), owner, "native viewer shell teardown")
        assert chat_running()
        print("PASS: AppKit displayed a remote-only file and disabled stale input after SSH disconnected.")

        remaining = Terminal(stack, second, workspace, epoch)
        assert remaining.admission == {"type": "accepted"}, remaining.admission
        pid_file.unlink()
        viewer = native_viewer("ssh-terminal-quit", "ssh-terminal-close.png")
        assert viewer.wait(timeout=20) == 0, (output / "ssh-terminal-quit.log").read_text()
        assert (output / "ssh-terminal-close.png").is_file()
        wait(lambda: no_process(int(pid_file.read_text())), owner, "shell from normally closed viewer")
        remaining.input("echo remaining-terminal-alive\r")
        remaining.expect(b"\r\nremaining-terminal-alive\r\n")
        assert chat_running()
        remaining.close()
        print("PASS: normal AppKit quit reaped its PTY while a second viewer and the active chat continued.")


if __name__ == "__main__":
    build, output = (Path(arg).resolve() for arg in sys.argv[1:])
    output.mkdir(parents=True)
    verify(build, output)
