#!/usr/bin/env python3
"""Verify the macOS viewer with a disposable OpenSSH server and Kraken owner.

Build kraken and kraken-server in the debug profile first, then run
python3 tests/ssh_workspace.py DEBUG_BUILD_DIR NEW_OUTPUT_DIR on macOS.
"""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import plistlib
import pwd
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time


def start(stack, argv, log, **kwargs):
    stream = stack.enter_context(log.open("wb"))
    process = subprocess.Popen(argv, stdout=stream, stderr=stream, **kwargs)

    def stop():
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=4)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()

    stack.callback(stop)
    return process


def wait(check, process, label):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        assert process.poll() is None, (label, process.returncode)
        result = check()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError(f"Timed out waiting for {label}")


def ssh_master(viewer, config):
    process_table = subprocess.check_output(["/bin/ps", "-axww", "-o", "pid=,ppid=,args="], text=True)
    processes = [parts for line in process_table.splitlines() if len(parts := line.split(None, 2)) == 3]
    supervisors = {
        int(pid) for pid, parent, args in processes
        if int(parent) == viewer.pid and args.endswith(" --ssh-supervise")
    }
    for pid, parent, args in processes:
        prefix = f"/usr/bin/ssh -F {config} -M -N -T -S "
        if int(parent) in supervisors and args.startswith(prefix) and args.endswith(" -- fixture-ssh"):
            control = Path(args[len(prefix):].split(maxsplit=1)[0])
            assert control.name == "control" and control.parent.parent == Path("/private/tmp"), control
            return int(parent), int(pid), control.parent
    return None


def no_process(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


def request(endpoint, kind, **fields):
    with socket.socket(socket.AF_UNIX) as peer:
        peer.settimeout(7)
        peer.connect(str(endpoint))
        frame = {"version": 1, "operation": {"type": kind, **fields}}
        peer.sendall(json.dumps(frame).encode() + b"\n")
        with peer.makefile("rb") as incoming:
            return json.loads(incoming.readline())


def configure_ssh(root, port):
    for name in ("host", "viewer", "wrong"):
        subprocess.run(["/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", root / name], check=True)
    (root / "authorized").write_text((root / "viewer.pub").read_text())
    (root / "authorized").chmod(0o600)
    (root / "known").write_text(f"[127.0.0.1]:{port} " + (root / "host.pub").read_text())
    (root / "unknown").touch()
    user = pwd.getpwuid(os.getuid()).pw_name
    (root / "sshd").write_text(
        f"Port {port}\nListenAddress 127.0.0.1\nHostKey {root}/host\n"
        f"AuthorizedKeysFile {root}/authorized\nPidFile {root}/pid\nAllowUsers {user}\n"
        "UsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n"
        "StrictModes no\nLogLevel VERBOSE\nAllowStreamLocalForwarding local\n"
    )
    for mode, key, known in [("trusted", "viewer", "known"), ("untrusted", "viewer", "unknown"),
                             ("unauthorized", "wrong", "known")]:
        (root / mode).write_text(
            f"Host fixture-ssh fixture-alt\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n"
            f"  IdentityFile {root}/{key}\n  IdentitiesOnly yes\n  GlobalKnownHostsFile /dev/null\n"
            f"  UserKnownHostsFile {root}/{known}\n"
            f"  LocalForward {root}/unused.sock {root}/owner.sock\n"
        )


def verify(build, output):
    fixtures = Path(__file__).resolve().parent
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kraken-ssh-test-")))
        workspace = root / "remote-workspace"
        workspace.mkdir()
        notes = workspace / "review-notes.md"
        text = "# SSH workspace fixture\n\nLine 3\nLine 4\n\nReview this line 🦀\n"
        notes.write_text(text)
        (workspace / ".ssh-reconnect-fixture").touch()
        other = root / "other-workspace"
        other.mkdir()
        outside = other / "outside.txt"
        outside.write_text("Outside the selected workspace.")
        (workspace / "escape.txt").symlink_to(outside)
        endpoint = root / "owner.sock"
        config = root / "claude"
        config.mkdir()
        (config / "signed-in").touch()
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        configure_ssh(root, port)

        env = {name: os.environ[name] for name in ("PATH", "TMPDIR", "LANG") if name in os.environ}
        env.update(CODEX_CLIENT_VISUAL_FIXTURE="1", CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark")
        owner = start(stack, [build / "kraken-server", "--workspace", workspace,
                              "--control-socket", endpoint, "--codex", fixtures / "fake_server.py",
                              "--claude", fixtures / "fake_claude.py"], output / "owner.log",
                      cwd=root, env=dict(env, CLAUDE_CONFIG_DIR=str(config), CODEX_CLIENT_SNAPSHOT_VIEW="owner-artifact"))
        wait(endpoint.exists, owner, "workspace owner")
        identity = request(endpoint, "owner_hello", workspace=str(workspace))
        assert identity["type"] == "hello", identity

        sshd = start(stack, ["/usr/sbin/sshd", "-D", "-e", "-f", root / "sshd"], output / "ssh.log")
        wait(lambda: "Server listening" in (output / "ssh.log").read_text(), sshd, "SSH server")
        app = root / "Kraken SSH Fixture.app"
        binary = app / "Contents/MacOS/kraken"
        binary.parent.mkdir(parents=True)
        (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleExecutable": "kraken", "CFBundleIdentifier": "com.kraken.ssh-fixture",
            "CFBundleName": "Kraken SSH Fixture", "CFBundlePackageType": "APPL",
        }))
        subprocess.run(["/bin/cp", "-c", build / "kraken", binary], check=True)
        subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
        sandbox = ["/usr/bin/sandbox-exec", "-p",
                   f'(version 1)(allow default)(deny file-read-data (subpath "{workspace}"))']
        no_local_access = subprocess.run([*sandbox, "/bin/cat", notes], capture_output=True)
        assert no_local_access.returncode != 0 and b"Operation not permitted" in no_local_access.stderr

        def args(mode, project, remote_socket, filename):
            return [*sandbox, binary, "--ssh-host", "fixture-ssh", "--ssh-config", root / mode,
                    "--workspace", project, "--owner-socket", remote_socket,
                    "--resume", "fixture-thread", "--snapshot", output / filename]

        def capture(mode, filename):
            check = subprocess.run(args("trusted", workspace, endpoint, filename),
                                   env=dict(env, CODEX_CLIENT_SNAPSHOT_VIEW=mode),
                                   capture_output=True, text=True, timeout=28)
            assert check.returncode == 0 and (output / filename).is_file(), check.stderr
            return check.stderr

        def tunnels():
            return set(Path("/private/tmp").glob("kraken-ssh-????????-????-????-????-????????????"))

        initial_tunnels = tunnels()
        for mode, project, remote_socket, message in [
            ("untrusted", workspace, endpoint, "SSH refused the host key"),
            ("unauthorized", workspace, endpoint, "SSH authentication failed"),
            ("trusted", other, endpoint, "remote Kraken owner does not serve this workspace"),
            ("trusted", workspace, root / "missing.sock", "remote Kraken workspace owner did not respond"),
        ]:
            result = subprocess.run(args(mode, project, remote_socket, "unexpected.png"),
                                    env=env, capture_output=True, text=True, timeout=18)
            assert result.returncode == 1 and message in result.stderr, (mode, message, result.stderr)
            assert not tunnels() - initial_tunnels, "SSH tunnel leaked after connection error"
        print("PASS: unknown host key, wrong login key, wrong workspace, and unreachable owner.")

        capture("chat", "ssh-chat.png")
        assert not tunnels() - initial_tunnels, "SSH tunnel leaked on AppKit quit"
        result = capture("owner-artifact", "ssh-preview.png")
        assert "Verified line 6 selection" in result, result
        assert (output / "ssh-preview.copy.md").read_text() == text
        print("PASS: viewer listed and opened the owner chat and previewed bytes it could not read locally.")

        viewer_state = root / "ssh-viewer.json"
        viewer = start(stack, args("trusted", workspace, endpoint, "ssh-disconnected.png") + ["--state", viewer_state],
                       output / "viewer.log", env=dict(env, CODEX_CLIENT_SNAPSHOT_VIEW="ssh-reconnect"))
        wait((output / "ssh-disconnected.opened").exists, viewer, "AppKit chat ready")
        duplicate = subprocess.run(args("trusted", workspace, endpoint, "duplicate.png") + ["--state", viewer_state],
                                   env=env, capture_output=True, text=True, timeout=12)
        assert duplicate.returncode == 1 and "already open in a Kraken window" in duplicate.stderr, duplicate.stderr
        supervisor_pid, master_pid, private = wait(lambda: ssh_master(viewer, root / "trusted"), viewer, "viewer SSH master")
        assert stat.S_IMODE(private.stat().st_mode) == 0o700
        forward = private / "owner"
        assert stat.S_IMODE(forward.stat().st_mode) & 0o077 == 0
        query = {"workspace": str(workspace), "search": "", "archived": False, "pinned_only": False, "cursor": None}
        page = request(forward, "catalog", engine=identity["engine"], query=query)
        assert any(row["id"] == "fixture-thread" for row in page["page"]["rows"]), page
        for filename in [str(outside), "escape.txt"]:
            result = request(forward, "read_workspace_file", engine=identity["engine"],
                             workspace=str(workspace), reference={"path": filename, "line": None})
            assert "Choose a file inside this workspace." == result["result"]["Err"], result
        parked = root / "parked-workspace"
        workspace.rename(parked)
        try:
            workspace.symlink_to(other, target_is_directory=True)
            result = request(forward, "read_workspace_file", engine=identity["engine"],
                             workspace=str(workspace), reference={"path": "outside.txt", "line": None})
            assert "Choose a file inside this workspace." == result["result"]["Err"], result
        finally:
            workspace.unlink(missing_ok=True)
            parked.rename(workspace)
        assert not (root / "unused.sock").exists()
        os.kill(master_pid, signal.SIGTERM)
        wait((output / "ssh-disconnected.reconnected.png").exists, viewer, "same chat after SSH reconnect")
        assert not (workspace / "ssh-submissions.jsonl").exists(), "Reconnect submitted the draft"
        assert tunnels() - initial_tunnels == {private}, "Reconnect replaced the viewer's local socket"
        assert request(forward, "owner_hello", workspace=str(workspace)) == identity
        renewed_supervisor, renewed_master, renewed_path = ssh_master(viewer, root / "trusted")
        assert renewed_master != master_pid and renewed_supervisor == supervisor_pid and renewed_path == private
        (output / "ssh-disconnected.explicit-send").touch()
        assert viewer.wait(timeout=16) == 0, (output / "viewer.log").read_text()
        assert (output / "ssh-disconnected.png").is_file()
        assert no_process(supervisor_pid) and no_process(renewed_master)
        received = [json.loads(line) for line in (workspace / "ssh-submissions.jsonl").read_text().splitlines()]
        assert received == [["fixture-thread", "Typed while disconnected.\nStill in the draft."]], received
        assert not tunnels() - initial_tunnels, "SSH tunnel leaked after disconnect"
        assert request(endpoint, "owner_hello", workspace=str(workspace)) == identity
        print("PASS: dropped SSH tunnel recovered the selected chat in place, with one send after a click.")
        print("PASS: workspace boundary held and owner survived teardown.")

        alternate_endpoint = root / "alternate.sock"
        alternate = start(stack, [build / "kraken-server", "--workspace", other,
                                  "--control-socket", alternate_endpoint, "--codex", fixtures / "fake_server.py",
                                  "--claude", "/usr/bin/false"], output / "other-owner.log",
                          cwd=root, env=dict(env, CODEX_CLIENT_SNAPSHOT_VIEW="chat"))
        wait(alternate_endpoint.exists, alternate, "alternate workspace owner")
        local = root / "local-project"
        local.mkdir()
        settings = root / "picker-settings.json"
        (output / "ssh-picker.targets.json").write_text(json.dumps([
            {"host": host, "workspace": str(project), "socket": str(owner_socket), "config": str(root / "trusted")}
            for host, project, owner_socket in
            [("fixture-ssh", workspace, endpoint), ("fixture-alt", other, alternate_endpoint)]
        ]))
        picker = subprocess.run([binary, "--workspace", local, "--state", settings,
                                 "--codex", fixtures / "fake_server.py", "--no-claude",
                                 "--snapshot", output / "ssh-picker.png"],
                                env=dict(env, CODEX_CLIENT_SNAPSHOT_VIEW="ssh-picker"),
                                capture_output=True, text=True, timeout=28)
        assert picker.returncode == 0, picker.stderr
        assert all((output / f"ssh-picker.{i}{suffix}.png").is_file()
                   for i in range(2) for suffix in ("", ".workspace")), picker.stderr
        saved = json.loads(settings.read_text())
        assert saved["selected"] == str(local)
        assert [item["host"] for item in saved["ssh_workspaces"]] == ["fixture-ssh", "fixture-alt"]
        assert not tunnels() - initial_tunnels, "SSH project window leaked its tunnel"
        print("PASS: the native SSH picker saved and opened two workspaces and kept the local selection.")

        def launch_for_signal(name, config):
            return start(stack, [*sandbox, binary, "--ssh-host", "fixture-ssh", "--ssh-config", config,
                                 "--workspace", workspace, "--owner-socket", endpoint,
                                 "--state", root / f"{name}.json", "--resume", "fixture-thread"],
                         output / f"{name}.log", env=env, start_new_session=True)

        def wait_forward(process):
            def attached():
                tunnel = ssh_master(process, root / "trusted")
                if tunnel and (tunnel[2] / "owner").exists():
                    return tunnel
            return wait(attached, process, "authenticated viewer")

        def stop_viewer(viewer, tunnel, sig):
            helper_pid, child_pid, directory = tunnel
            os.killpg(viewer.pid, sig)
            assert viewer.wait(timeout=6) == -sig
            wait(lambda: no_process(helper_pid) and no_process(child_pid) and not directory.exists(),
                 owner, f"SSH master, helper and private socket cleanup after {sig.name}")

        companion = launch_for_signal("companion", root / "trusted")
        companion_tunnel = wait_forward(companion)
        for sig in (signal.SIGTERM, signal.SIGKILL):
            target = launch_for_signal(sig.name, root / "trusted")
            target_tunnel = wait_forward(target)
            assert request(target_tunnel[2] / "owner", "owner_hello", workspace=str(workspace)) == identity
            stop_viewer(target, target_tunnel, sig)
            assert ssh_master(companion, root / "trusted") == companion_tunnel
            assert request(companion_tunnel[2] / "owner", "owner_hello", workspace=str(workspace)) == identity
        print("PASS: SIGTERM and SIGKILL of the viewer group reaped only its own SSH helper, master and sockets.")

        with socket.socket() as stalled:
            stalled.bind(("127.0.0.1", 0))
            stalled.listen()
            stalled.settimeout(5)
            bind_port = stalled.getsockname()[1]
            stalled_config = root / "stalled-config"
            stalled_config.write_text((root / "trusted").read_text().replace(f"Port {port}\n", f"Port {bind_port}\n"))
            victim = launch_for_signal("stalled", stalled_config)
            handshake, _ = stalled.accept()
            with handshake:
                unready = wait(lambda: ssh_master(victim, stalled_config), victim, "SSH handshake in progress")
                assert not (unready[2] / "owner").exists()
                stop_viewer(victim, unready, signal.SIGKILL)
        assert request(companion_tunnel[2] / "owner", "owner_hello", workspace=str(workspace)) == identity
        stop_viewer(companion, companion_tunnel, signal.SIGTERM)
        assert request(endpoint, "owner_hello", workspace=str(workspace)) == identity
        assert not tunnels() - initial_tunnels
        print("PASS: a killed viewer cancelled an in-flight SSH handshake and left the owner running.")


if __name__ == "__main__":
    build, output = (Path(arg).resolve() for arg in sys.argv[1:])
    output.mkdir(parents=True)
    verify(build, output)
