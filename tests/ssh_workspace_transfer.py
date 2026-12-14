#!/usr/bin/env python3
"""Copy a real dirty checkout through two authenticated Protobuf connections."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile

from ssh_git_review import git, init
from ssh_workspace import request, start, wait
from fixtures.protobuf_pairing import prepare


def verify(build, output):
    fixtures = Path(__file__).resolve().parent
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kt-")))
        source = root / "source"
        destination = root / "destination"
        source.mkdir()
        destination.mkdir()
        init(source)
        (source / "tracked.txt").write_text("original\n")
        git(source, "add", "tracked.txt")
        git(source, "commit", "-qm", "Workspace transfer seed")
        (source / "tracked.txt").write_text("staged edit\n")
        git(source, "add", "tracked.txt")
        (source / "tracked.txt").write_text("working edit\n")
        (source / "selected.txt").write_text("carry to the destination\n")
        (source / "leave-behind.txt").write_text("stays on the source\n")
        commit = git(source, "rev-parse", "HEAD")
        before = git(source, "status", "--porcelain=v1")

        source_socket = root / "source.sock"
        destination_socket = root / "destination.sock"
        source_pairing = root / "source-pairing"
        destination_pairing = root / "destination-pairing"
        source_link, _ = prepare(source_pairing)
        destination_link, installation_id = prepare(destination_pairing)
        for workspace, endpoint, pairing in [(source, source_socket, source_pairing),
                                              (destination, destination_socket, destination_pairing)]:
            log = output / f"{workspace.name}.log"
            server = start(stack, [build / "kraken-server", "--workspace", workspace,
                                   "--control-socket", endpoint, "--owner-link", pairing / "server.json",
                                   "--codex", fixtures / "fake_server.py", "--claude", "/usr/bin/false"], log)
            wait(lambda: "Kraken Protobuf listening" in log.read_text(), server, "workspace owner listener")
        identity = request(source_socket, "owner_hello", workspace=str(source))

        app = root / "Kraken Transfer Fixture.app"
        viewer = app / "Contents/MacOS/kraken"
        viewer.parent.mkdir(parents=True)
        (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleExecutable": "kraken", "CFBundleIdentifier": "com.kraken.ssh-transfer-fixture",
            "CFBundleName": "Kraken Transfer Fixture", "CFBundlePackageType": "APPL",
        }))
        subprocess.run(["/bin/cp", "-c", build / "kraken", viewer], check=True)
        subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
        for label, name, source_args in [
            ("workspace-transfer", "copied-project", [
                "--remote-host", "fixture", "--owner-link", source_link,
            ]),
            ("local-workspace-transfer", "copied-local-project", [
                "--codex", fixtures / "fake_server.py", "--no-claude",
            ]),
        ]:
            picture = output / f"{label}.png"
            picture.with_suffix(".target.json").write_text(json.dumps({
                "destination": {
                    "host": "fixture-alt", "workspace": str(destination),
                    "config": str(destination_link), "installation_id": installation_id,
                },
                "name": name,
                "selected": ["selected.txt"],
            }))
            result = subprocess.run([viewer, "--workspace", source, *source_args, "--snapshot", picture],
                                    env=dict(os.environ, CODEX_CLIENT_VISUAL_FIXTURE="1",
                                             CODEX_CLIENT_SNAPSHOT_VIEW="ssh-transfer",
                                             CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark"),
                                    capture_output=True, text=True, timeout=40)
            (output / f"{label}.log").write_text(result.stdout + result.stderr)
            assert result.returncode == 0 and picture.is_file(), result.stderr
            assert picture.with_suffix(".opened.png").is_file(), result.stderr
            copy = destination / name
            assert git(copy, "rev-parse", "HEAD") == commit
            assert git(copy, "branch", "--show-current") == "fixture-main\n"
            assert git(copy, "show", ":tracked.txt") == "staged edit\n"
            assert (copy / "tracked.txt").read_text() == "working edit\n"
            assert (copy / "selected.txt").read_text() == "carry to the destination\n"
            assert not (copy / "leave-behind.txt").exists()
            assert copy.stat().st_mode & 0o777 == 0o700
            assert git(source, "status", "--porcelain=v1") == before
            assert request(source_socket, "owner_hello", workspace=str(source)) == identity
            assert request(destination_socket, "owner_hello", workspace=str(copy)) == {"type": "wrong_workspace"}
            print(f"PASS: {label} preserved the source and opened the verified copy on its own Protobuf connection.")


if __name__ == "__main__":
    build, output = (Path(arg).resolve() for arg in sys.argv[1:])
    output.mkdir(parents=True)
    verify(build, output)
