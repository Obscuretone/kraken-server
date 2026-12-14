#!/usr/bin/env python3
"""Verify paired workspace isolation and an AppKit preview of an owner-only file."""
from contextlib import ExitStack
import os
from pathlib import Path
import plistlib
import subprocess
import tempfile

from fixtures.owner_process import request, run_fixture, start, wait_paired
from fixtures.protobuf_pairing import prepare


def verify(build, output, owner_only):
    fixtures = Path(__file__).resolve().parent
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kr-art-")))
        workspace = root / "remote-workspace"
        workspace.mkdir()
        notes = workspace / "review-notes.md"
        text = "# Paired workspace fixture\n\nLine 3\nLine 4\n\nReview this line 🦀\n"
        notes.write_text(text)
        other = root / "other-workspace"
        other.mkdir()
        outside = other / "outside.txt"
        outside.write_text("Outside the selected workspace.")
        (workspace / "escape.txt").symlink_to(outside)
        endpoint = root / "owner.sock"
        config = root / "claude"
        config.mkdir()
        (config / "signed-in").touch()
        pairing = root / "pairing"
        link, _ = prepare(pairing)
        env = {name: os.environ[name] for name in ("PATH", "TMPDIR", "LANG") if name in os.environ}
        env.update(CODEX_CLIENT_VISUAL_FIXTURE="1", CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark")
        owner = start(stack, [build / "kraken-server", "--workspace", workspace,
                              "--control-socket", endpoint, "--owner-link", pairing / "server.json",
                              "--codex", fixtures / "fake_server.py",
                              "--claude", fixtures / "fake_claude.py"], output / "owner.log",
                      cwd=root, env=dict(env, CLAUDE_CONFIG_DIR=str(config), CODEX_CLIENT_SNAPSHOT_VIEW="owner-artifact"))
        wait_paired(owner, output / "owner.log")
        identity = request(endpoint, "owner_hello", workspace=str(workspace))
        assert identity["type"] == "hello", identity

        query = {"workspace": str(workspace), "search": "", "archived": False, "pinned_only": False, "cursor": None}
        page = request(endpoint, "catalog", engine=identity["engine"], query=query)
        assert any(row["id"] == "fixture-thread" for row in page["page"]["rows"]), page
        for filename in [str(outside), "escape.txt"]:
            result = request(endpoint, "read_workspace_file", engine=identity["engine"],
                             workspace=str(workspace), reference={"path": filename, "line": None})
            assert "Choose a file inside this workspace." == result["result"]["Err"], result
        parked = root / "parked-workspace"
        workspace.rename(parked)
        try:
            workspace.symlink_to(other, target_is_directory=True)
            result = request(endpoint, "read_workspace_file", engine=identity["engine"],
                             workspace=str(workspace), reference={"path": "outside.txt", "line": None})
            assert "Choose a file inside this workspace." == result["result"]["Err"], result
        finally:
            workspace.unlink(missing_ok=True)
            parked.rename(workspace)
        print("PASS: the owner restricted its catalog and rejected paths outside the workspace.")
        if owner_only:
            return

        app = root / "Kraken Paired Fixture.app"
        binary = app / "Contents/MacOS/kraken"
        binary.parent.mkdir(parents=True)
        (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleExecutable": "kraken", "CFBundleIdentifier": "com.kraken.paired-fixture",
            "CFBundleName": "Kraken Paired Fixture", "CFBundlePackageType": "APPL",
        }))
        subprocess.run(["/bin/cp", "-c", build / "kraken", binary], check=True)
        subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
        sandbox = ["/usr/bin/sandbox-exec", "-p",
                   f'(version 1)(allow default)(deny file-read-data (subpath "{workspace}"))']
        no_local_access = subprocess.run([*sandbox, "/bin/cat", notes], capture_output=True)
        assert no_local_access.returncode != 0 and b"Operation not permitted" in no_local_access.stderr

        def capture(config, project, mode, filename, accepted):
            picture = output / filename
            args = [*sandbox, binary, "--owner-link", config, "--remote-host", "fixture-owner",
                    "--workspace", project, "--resume", "fixture-thread", "--snapshot", picture]
            check = subprocess.run(args, env=dict(env, CODEX_CLIENT_SNAPSHOT_VIEW=mode),
                                   capture_output=True, text=True, timeout=28)
            if accepted:
                assert check.returncode == 0 and picture.is_file(), check.stderr
            else:
                assert check.returncode != 0 and not picture.exists(), (config.name, check.stderr)
            return check.stderr

        capture(link, workspace, "chat", "paired-chat.png", True)
        for bad in ("wrong-token", "wrong-identity", "wrong-certificate", "plaintext"):
            capture(pairing / f"{bad}.json", workspace, "chat", f"{bad}.png", False)
        capture(link, other, "chat", "wrong-workspace.png", False)
        result = capture(link, workspace, "owner-artifact", "paired-preview.png", True)
        assert "Verified line 6 selection" in result, result
        assert (output / "paired-preview.copy.md").read_text() == text
        print("PASS: pinned owner access, four invalid pairings, wrong workspace and file preview.")


if __name__ == "__main__":
    run_fixture(verify)
