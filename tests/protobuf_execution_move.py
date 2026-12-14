#!/usr/bin/env python3
"""Verify signed native chat moves, destination selection and outage recovery."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import sys
import tempfile
from uuid import uuid4

from fixtures.protobuf_pairing import prepare
from fixtures.owner_process import start, wait


def verify(build, output, case):
    output.mkdir(parents=True, exist_ok=True)
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="km-")))
        local, remote = root / "mac-project", root / "owner-project"
        local_profile, remote_profile = root / "local-codex", root / "owner-codex"
        settings = root / "Library/Application Support/Kraken/projects.json"
        settings.parent.mkdir(parents=True)
        for workspace in (local, remote):
            workspace.mkdir()
            (workspace / "recovery-case").write_text("confirmed-release")
        (local_profile / "sessions").mkdir(parents=True)
        remote_profile.mkdir()
        session = str(uuid4())
        claude = case == "claude"
        thread = f"claude-{session}" if claude else session
        title = "Move fixture chat"
        rollout = local_profile / "sessions" / f"rollout-fixture-{thread}.jsonl"
        if claude:
            profiles = root / "local-claude", root / "owner-claude"
            for profile in profiles:
                profile.mkdir(mode=0o700)
            local_slug = re.sub(r"[^A-Za-z0-9]", "-", str(local))
            remote_slug = re.sub(r"[^A-Za-z0-9]", "-", str(remote))
            rollout = profiles[0] / "projects" / local_slug / f"{session}.jsonl"
            expected_remote = profiles[1] / "projects" / remote_slug / f"{session}.jsonl"
            rollout.parent.mkdir(parents=True)
            prompt = str(uuid4())
            rows = [
                {"type": "user", "uuid": prompt, "message": {"role": "user", "content": "Disposable move history."}},
                {"type": "assistant", "uuid": str(uuid4()), "parentUuid": prompt, "message": {
                    "role": "assistant", "content": [{"type": "text", "text": "Reply saved on the linked owner."}],
                }},
                {"type": "custom-title", "customTitle": title},
            ]
            rollout.write_text("".join(json.dumps(dict(row, cwd=str(local), sessionId=session)) + "\n" for row in rows))
            rollout.chmod(0o600)
        else:
            rollout.write_text("\n".join(map(json.dumps, [
                {"type": "session_meta", "payload": {
                    "id": thread, "timestamp": "2026-12-09T20:30:00.000Z", "model_provider": "openai",
                    "cwd": str(local), "cli_version": "0.170.0",
                }},
                {"type": "response_item", "payload": {"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "Disposable move history."}]}},
            ])) + "\n")
        settings.write_text(json.dumps({"projects": [{"name": "mac-project", "folder": str(local)}], "selected": str(local)}))
        source_env = dict(os.environ, HOME=str(root), KRAKEN_FIXTURE_THREAD_ID=session,
                          KRAKEN_FIXTURE_THREAD_TITLE=title, KRAKEN_FIXTURE_CATALOG="1",
                          KRAKEN_FIXTURE_MOVE_HISTORY="1")
        fixture = Path(__file__).resolve().parent / "fixtures/codex_recovery.py"
        pairing = root / "pairing"
        config, installation_id = prepare(pairing)
        claude_fixture = fixture.parents[1] / "fake_claude.py"
        server_args = [build / "kraken-server", "--workspace", remote, "--codex", fixture,
                       "--claude", claude_fixture if claude else "/usr/bin/false"]
        owner_args = [*server_args, "--control-socket", root / "owner.sock", "--owner-link", pairing / "server.json"]
        owner_env = dict(source_env, CODEX_HOME=str(remote_profile), KRAKEN_FIXTURE_FIND_IMPORTED="1")
        if claude:
            source_env["CLAUDE_CONFIG_DIR"] = str(profiles[0])
            owner_env["CLAUDE_CONFIG_DIR"] = str(profiles[1])
        owner_log = output / "owner.log"
        owner = start(stack, owner_args, owner_log, env=owner_env)
        wait(lambda: "Kraken Protobuf listening" in owner_log.read_text(), owner, "paired owner")
        picture = output / "execution-move.png"
        for suffix in (".png", ".review.png", ".review.continue", ".review.error.png",
                       ".retry", ".retry-review.png", ".retry-review.error.png", ".retried.png", ".return-review.png",
                       ".return-review.outcome.txt", ".returned.png", ".alternate.json", ".review.destination.png"):
            picture.with_suffix(suffix).unlink(missing_ok=True)
        picture.with_suffix(".target.json").write_text(json.dumps({
            "host": "Move owner", "workspace": str(remote), "config": str(config),
            "installation_id": installation_id,
        }))
        if case == "multi":
            alternate_pairing = root / "alternate-pairing"
            alternate_config, alternate_id = prepare(alternate_pairing)
            alternate_profile = root / "alternate-codex"
            alternate_profile.mkdir()
            alternate_log = output / "alternate.log"
            alternate = start(stack, [*server_args, "--control-socket", root / "alternate.sock",
                                      "--owner-link", alternate_pairing / "server.json"],
                              alternate_log, env=dict(owner_env, CODEX_HOME=str(alternate_profile)))
            wait(lambda: "Kraken Protobuf listening" in alternate_log.read_text(), alternate, "alternate paired owner")
            picture.with_suffix(".alternate.json").write_text(json.dumps({
                "host": "Alternate owner", "workspace": str(remote), "config": str(alternate_config),
                "installation_id": alternate_id,
            }))
        sandbox = ["/usr/bin/sandbox-exec", "-p", '(version 1)(allow default)(deny process-exec (literal "/usr/bin/ssh"))']
        viewer_log = output / "viewer.log"
        provider = ["--claude", claude_fixture] if claude else ["--no-claude"]
        viewer = start(stack, [*sandbox, build / "kraken", "--workspace", local, "--state", settings, "--codex", fixture,
                               "--resume", thread, *provider, "--snapshot", picture],
                       viewer_log, env=dict(source_env, CODEX_HOME=str(local_profile), CODEX_CLIENT_VISUAL_FIXTURE="1",
                           CODEX_CLIENT_SNAPSHOT_VIEW="execution-move-window", CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark",
                           KRAKEN_FIXTURE_MOVE_CASE=case, KRAKEN_FIXTURE_MOVE_DESTINATION=installation_id))
        if case in ("offline", "reconnect", "changed", "multi"):
            wait(lambda: picture.with_suffix(".review.png").is_file(), viewer, "signed move review")
            if case == "multi":
                assert picture.with_suffix(".review.destination.png").is_file()
            owner.terminate()
            owner.wait(timeout=5)
            picture.with_suffix(".review.continue").touch()
            if case == "offline":
                assert viewer.wait(timeout=20) == 0 and "EXECUTION MOVE FAILURE WINDOW PASS" in viewer_log.read_text(), viewer_log.read_text()
            else:
                wait(lambda: picture.is_file(), viewer, "Mac after the interrupted move")
            assert picture.is_file() and picture.with_suffix(".review.error.png").is_file()
            assert not list(remote_profile.joinpath("sessions").rglob(f"rollout-*-{thread}.jsonl"))
            assert "Disposable move history." in rollout.read_text()
            if case == "offline":
                print("PASS: Losing the destination after review kept the Mac owner, window, selection, filter, history, draft and attachment.")
                return
            if case == "changed":
                with rollout.open("a") as stream:
                    row = {"type": "response_item", "payload": {"type": "message", "role": "assistant",
                           "content": [{"type": "output_text", "text": "A later reply from the Mac."}]}}
                    print(json.dumps(row), file=stream)
            restarted_log = output / "restarted-owner.log"
            restarted = start(stack, owner_args, restarted_log, env=owner_env)
            wait(lambda: "Kraken Protobuf listening" in restarted_log.read_text(), restarted, "restarted paired owner")
            picture.with_suffix(".retry").touch()
            assert viewer.wait(timeout=30) == 0 and "EXECUTION MOVE RETRY WINDOW PASS" in viewer_log.read_text(), viewer_log.read_text()
            assert picture.with_suffix(".retried.png").is_file()
            assert picture.with_suffix(".retry-review.png").is_file() == (case == "changed")
            if case == "changed":
                imported = next(remote_profile.joinpath("sessions").rglob(f"rollout-*-{thread}.jsonl"))
                assert "A later reply from the Mac." in imported.read_text()
                print("PASS: A newer source reply got a fresh review and reached the restarted owner with the edited draft.")
            elif case == "multi":
                assert alternate.poll() is None, "the other paired owner stayed online"
                assert list(remote_profile.joinpath("sessions").rglob(f"rollout-*-{thread}.jsonl"))
                assert not list(alternate_profile.joinpath("sessions").rglob(f"rollout-*-{thread}.jsonl"))
                assert not list((root / "alternate.chat-staging").glob("*"))
                print("PASS: The chooser selected the second paired owner, and Finish Move used it after restart even with another owner serving the same path.")
            else:
                print("PASS: Finish Move reused the review after the owner restarted and kept the edited draft.")
            return
        assert viewer.wait(timeout=45) == 0 and "EXECUTION MOVE AND RETURN WINDOW PASS" in viewer_log.read_text(), viewer_log.read_text()
        for suffix in (".png", ".review.png", ".return-review.png", ".returned.png"):
            assert picture.with_suffix(suffix).is_file(), suffix
        imported = expected_remote if claude else next(remote_profile.joinpath("sessions").rglob(f"rollout-*-{thread}.jsonl"))
        assert "Disposable move history." in imported.read_text()
        assert "Reply saved on the linked owner." in rollout.read_text()
        scope = "This Project" if case == "project" else "All Projects"
        print(f"PASS: Signed round trip in {scope} kept the original Mac window, selected sidebar row, filter and drafts.")


if __name__ == "__main__":
    build, output = (Path(value).resolve() for value in sys.argv[1:])
    verify(build, output, "all")
    verify(build, output / "this-project", "project")
    verify(build, output / "offline", "offline")
    verify(build, output / "reconnect", "reconnect")
    verify(build, output / "changed", "changed")
    verify(build, output / "multi", "multi")
    verify(build, output / "claude", "claude")
