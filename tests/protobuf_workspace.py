#!/usr/bin/env python3
"""Check the native Runs on picker with a connected and disconnected Protobuf owner."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import sys
import tempfile

from fixtures.protobuf_pairing import prepare
from fixtures.owner_process import start, wait


def verify(build, output):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kp-")))
        local = root / "mac-project"
        remote = root / "remote-project"
        local.mkdir()
        remote.mkdir()
        fixture = Path(__file__).resolve().parent / "fake_server.py"
        socket_path = root / "owner.sock"
        profile = root / "test-codex"
        profile.mkdir(mode=0o700)
        provider = dict(os.environ, CODEX_HOME=str(profile), HOME=str(root))
        pairing = root / "pairing"
        config, installation_id = prepare(pairing)
        log = output / "owner.log"
        owner = start(stack, [build / "kraken-server", "--workspace", remote, "--control-socket", socket_path,
                              "--owner-link", pairing / "server.json", "--codex", fixture, "--claude", "/usr/bin/false"],
                      log, env=dict(provider, KRAKEN_LINKED_SIDEBAR_FIXTURE="owner"))
        wait(lambda: "Kraken Protobuf listening" in log.read_text(), owner, "in-process Protobuf listener")
        picture = output / "runs-on.png"
        picture.with_suffix(".target.json").write_text(json.dumps({
            "host": "Protobuf fixture", "workspace": str(remote), "config": str(config),
            "installation_id": installation_id,
        }))
        args = [build / "kraken", "--workspace", local, "--state", root / "projects.json", "--codex", fixture,
                "--no-claude", "--snapshot", picture]
        # A connection that tries an SSH subprocess must fail in this fixture.
        sandbox = ["/usr/bin/sandbox-exec", "-p", '(version 1)(allow default)(deny process-exec (literal "/usr/bin/ssh"))']
        viewer_log = output / "viewer.log"
        viewer = start(stack, [*sandbox, *args], viewer_log, env=dict(
            provider, KRAKEN_LINKED_SIDEBAR_FIXTURE="mac", CODEX_CLIENT_VISUAL_FIXTURE="1", CODEX_CLIENT_SNAPSHOT_VIEW="run-location",
            CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark"))
        wait(lambda: "RUN-LOCATION MAC READY" in viewer_log.read_text(), viewer, "Mac window after the round trip")
        owner.terminate()
        owner.wait(timeout=5)
        assert viewer.wait(timeout=25) == 0 and "RUN-LOCATION PASS" in viewer_log.read_text(), viewer_log.read_text()
        assert picture.with_suffix(".remote.png").is_file() and picture.with_suffix(".offline.png").is_file()
        assert picture.with_suffix(".handoff.png").is_file()
        assert picture.with_suffix(".current-owner-row.png").is_file()
        assert picture.with_suffix(".linked-sidebar.png").is_file()
        assert picture.with_suffix(".linked-archive.png").is_file()
        assert picture.with_suffix(".linked-open-unavailable.png").is_file()
        assert picture.with_suffix(".linked-same-window.png").is_file()
        assert (remote / ".fixture-linked-send").is_file() and not (local / ".fixture-linked-send").exists()
        assert picture.with_suffix(".owner-chat.png").is_file()
        print("PASS: The existing AppKit sidebar row gained the published owner and opened the same chat over Protobuf.")
        print("PASS: A pending destination kept the source row read-only, and publication preserved selection and the source draft.")
        print("PASS: All Projects fetched a second page directly from the linked owner while its window was filtered. Search, pins, deduplication and reopening passed.")
        print("PASS: The Mac archived and restored a saved Codex chat on the linked owner from its sidebar, keeping the Mac draft open.")
        print("PASS: A linked owner refused a listed chat. The Mac kept its window, sidebar filters, selection and draft, then successfully opened another linked chat.")
        print("PASS: The linked chat used the original Mac window and sidebar, highlighted its row, and sent through the remote owner.")
        print("PASS: A disconnected owner left the Mac chat and draft visible.")


if __name__ == "__main__":
    build, output = (Path(value).resolve() for value in sys.argv[1:])
    output.mkdir(parents=True, exist_ok=True)
    verify(build, output)
