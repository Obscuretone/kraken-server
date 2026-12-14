#!/usr/bin/env python3
"""Verify managed SSH jobs and worktree edits from the native Mac viewer."""

from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile

from ssh_workspace import configure_ssh, request, start, wait


def private(path, data):
    path.write_text(data)
    path.chmod(0o600)


def verify(build, output):
    fixtures = Path(__file__).resolve().parent
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kj-")))
        first = root / "alpha"
        second = root / "beta"
        first.mkdir()
        second.mkdir()
        shell = str(Path("/bin/sh").resolve())
        (first / "run-tests.sh").write_text(
            'set -eu\n'
            'test -z "${KRAKEN_FIXTURE_PROVIDER_SECRET:-}"\n'
            'printf "started\\n" >> run-count\n'
            'printf "Running project tests\\n"\n'
            'while [ ! -f finish-tests ]; do /bin/sleep 0.05; done\n'
            'printf "All project tests passed\\n"\n'
        )
        (second / "run-tests.sh").write_text('printf "Beta output\\n"\n')
        replaceable = root / "reviewed-command"
        replaceable.write_text(f"#!{shell}\nexit 0\n")
        replaceable.chmod(0o700)
        routes = {}
        for workspace in [first, second]:
            key = secrets.token_hex(32)
            private(root / f"{workspace.name}.key", key + "\n")
            config = root / f"{workspace.name}.json"
            private(config, json.dumps({
                "key_sha256": hashlib.sha256(key.encode()).hexdigest(),
                "allow_file_edits": workspace == first,
                "jobs": {
                    "tests": {"label": "Project Tests", "argv": [shell, "run-tests.sh"], "timeout_seconds": 30},
                    "stale": {"label": "Executable Identity", "argv": [str(replaceable)], "timeout_seconds": 4},
                    "timeout": {"label": "Timeout Fixture", "argv": [shell, "-c", "/bin/sleep 60"], "timeout_seconds": 1},
                    "interrupt": {"label": "Shutdown Fixture", "argv": [
                        shell, "-c", 'echo "$$" > shutdown-pid; /bin/sleep 60',
                    ], "timeout_seconds": 30},
                },
            }))
            routes[workspace] = (root / f"{workspace.name}.sock", config, key)

        def owner(workspace, log):
            endpoint, config, _ = routes[workspace]
            child = start(stack, [build / "kraken-server", "--workspace", workspace,
                                  "--control-socket", endpoint, "--managed-workspace", "--managed-jobs", config,
                                  "--codex", fixtures / "fake_server.py", "--claude", "/usr/bin/false"],
                          output / log, env=dict(os.environ, KRAKEN_FIXTURE_PROVIDER_SECRET="synthetic"))
            wait(endpoint.exists, child, "managed job owner")
            return child

        first_owner = owner(first, "alpha.log")
        second_owner = owner(second, "beta.log")
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            configure_ssh(root, listener.getsockname()[1])
        with (root / "authorized").open("a") as keys:
            keys.write((root / "wrong.pub").read_text())
        first_ssh = root / "ssh-alpha"
        second_ssh = root / "ssh-beta"
        config = "\n".join(line for line in (root / "trusted").read_text().splitlines()
                           if "LocalForward " not in line) + "\n"
        first_ssh.write_text(config)
        second_ssh.write_text(config.replace(f"IdentityFile {root}/viewer", f"IdentityFile {root}/wrong"))
        daemon = start(stack, ["/usr/sbin/sshd", "-D", "-e", "-f", root / "sshd"], output / "ssh.log")
        wait(lambda: "Server listening" in (output / "ssh.log").read_text(), daemon, "SSH server")

        def forward(workspace, config_path, alias):
            endpoint = root / f"view-{workspace.name}.sock"
            process = start(stack, ["/usr/bin/ssh", "-N", "-T", "-F", config_path,
                                     "-L", f"{endpoint}:{routes[workspace][0]}",
                                     "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
                                     "-o", "ExitOnForwardFailure=yes", "-o", "StreamLocalBindMask=0177", alias],
                            output / f"view-{workspace.name}.log")
            wait(endpoint.exists, process, "private SSH forward")
            return endpoint, process

        first_forward, first_view = forward(first, first_ssh, "fixture-ssh")
        second_forward, _ = forward(second, second_ssh, "fixture-alt")

        def hello(endpoint, workspace):
            result = request(endpoint, "owner_hello", workspace=str(workspace))
            assert result["type"] == "inspection_owner", result
            return result["engine"]

        first_epoch = hello(first_forward, first)
        second_epoch = hello(second_forward, second)
        key_a, key_b = routes[first][2], routes[second][2]

        def job(endpoint, workspace, epoch, key, step, **fields):
            return request(endpoint, "managed_job", workspace=str(workspace), engine=epoch,
                           key=key, job=dict(step=step, **fields))

        def accepted(response, expected):
            assert response["type"] == "managed_job" and "Ok" in response["result"], response
            result = response["result"]["Ok"]
            assert result["type"] == expected, result
            return result

        def rejected(response, reason):
            assert response["type"] == "managed_job" and reason in response["result"].get("Err", ""), response

        assert job(first_forward, first, first_epoch, key_b, "list") == {"type": "managed_job_denied"}
        assert job(second_forward, first, second_epoch, key_a, "list") == {"type": "wrong_workspace"}
        pending = accepted(job(first_forward, first, first_epoch, key_a, "prepare", profile="tests"),
                           "review")["review"]
        assert pending["argv"] == [shell, "run-tests.sh"] and not (first / "run-count").exists()
        rejected(job(first_forward, first, first_epoch, key_a, "approve", id="unknown"), "stale")
        assert job(first_forward, first, first_epoch, key_b, "approve", id=pending["id"]) == {"type": "managed_job_denied"}
        rejected(job(second_forward, second, second_epoch, key_b, "approve", id=pending["id"]), "stale")
        stale = accepted(job(first_forward, first, first_epoch, key_a, "prepare", profile="stale"),
                         "review")["review"]
        replaceable.write_text(f"#!{shell}\nexit 1\n")
        rejected(job(first_forward, first, first_epoch, key_a, "approve", id=stale["id"]), "stale")
        assert not (first / "run-count").exists()
        first_view.terminate()
        first_view.wait(timeout=6)

        def native(picture, fields, kind="job"):
            picture.with_suffix(f".{kind}.json").write_text(json.dumps({"key": str(root / "alpha.key"), **fields}))
            viewer = subprocess.run(
                [build / "kraken", "--ssh-host", "fixture-ssh", "--ssh-config", first_ssh,
                 "--workspace", first, "--owner-socket", routes[first][0], "--snapshot", picture],
                env=dict(os.environ, CODEX_CLIENT_VISUAL_FIXTURE="1",
                         CODEX_CLIENT_SNAPSHOT_VIEW="managed-job" if kind == "job" else "managed-file-edit",
                         CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark"),
                capture_output=True, text=True, timeout=30,
            )
            picture.with_suffix(".log").write_text(viewer.stdout + viewer.stderr)
            assert viewer.returncode == 0 and picture.is_file(), viewer.stderr

        review_picture = output / "managed-job-review.png"
        native(review_picture, {"profile": "tests"})
        job_id = review_picture.with_suffix(".receipt").read_text()
        wait((first / "run-count").exists, first_owner, "test job starting after Mac approval")
        assert (first / "run-count").read_text() == "started\n"
        assert not (first / "finish-tests").exists()
        assert job(second_forward, second, second_epoch, key_a, "read", id=job_id) == {"type": "managed_job_denied"}
        rejected(job(second_forward, second, second_epoch, key_b, "read", id=job_id), "unavailable")
        assert second_owner.poll() is None
        (first / "finish-tests").touch()

        loopback = routes[first][0]
        def completed():
            run = accepted(job(loopback, first, first_epoch, key_a, "read", id=job_id), "run")["job"]
            return run if run["status"] != "running" else None

        run = wait(completed, first_owner, "approved test job completion after viewer quit")
        assert run["status"] == "succeeded" and run["output"] == "Running project tests\nAll project tests passed\n", run
        assert accepted(job(loopback, first, first_epoch, key_a, "approve", id=job_id), "run")["job"] == run
        assert (first / "run-count").read_text() == "started\n"
        assert (first / "run-count").stat().st_mode & 0o077 == 0
        first_owner.terminate()
        first_owner.wait(timeout=8)
        restarted = owner(first, "alpha-restarted.log")
        assert hello(loopback, first) != first_epoch
        native(output / "managed-job-result.png", {"id": job_id})
        epoch = hello(loopback, first)
        timeout = accepted(job(loopback, first, epoch, key_a, "prepare", profile="timeout"), "review")["review"]
        accepted(job(loopback, first, epoch, key_a, "approve", id=timeout["id"]), "run")

        def timed_out():
            run = accepted(job(loopback, first, epoch, key_a, "read", id=timeout["id"]), "run")["job"]
            return run if run["status"] != "running" else None

        assert wait(timed_out, restarted, "job timeout")["status"] == "timed_out"
        long_run = accepted(job(loopback, first, epoch, key_a, "prepare", profile="interrupt"), "review")["review"]
        accepted(job(loopback, first, epoch, key_a, "approve", id=long_run["id"]), "run")
        path = first / "shutdown-pid"
        pid = wait(lambda: int(path.read_text()) if path.exists() and path.stat().st_size else None,
                   restarted, "long job startup")
        restarted.terminate()
        restarted.wait(timeout=8)
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            pass
        else:
            raise AssertionError("the owner left its job process running after shutdown")
        stable = owner(first, "alpha-shutdown-recovered.log")
        epoch = hello(loopback, first)
        ending = accepted(job(loopback, first, epoch, key_a, "read", id=long_run["id"]), "run")["job"]
        assert ending["status"] == "interrupted" and stable.poll() is None, ending
        print("PASS: only the matching project key could list, approve or read a job; stale reviews were refused.")
        print("PASS: AppKit reviewed and approved an exact command, the Mac quit before completion, and a new SSH viewer reopened the saved result after owner restart.")
        print("PASS: approval retries reused the same receipt, provider environment stayed out of the command, and timeout and owner shutdown reaped their jobs.")

        def edit(endpoint, workspace, epoch, key, step, **fields):
            return request(endpoint, "managed_edit", workspace=str(workspace), engine=epoch,
                           key=key, edit=dict(step=step, **fields))

        def change(step, **fields):
            return edit(loopback, first, epoch, key_a, step, **fields)

        def approved(response, kind):
            assert response["type"] == "managed_edit" and "Ok" in response["result"], response
            payload = response["result"]["Ok"]
            assert payload["type"] == kind, payload
            return payload

        def refused(response, reason):
            assert response["type"] == "managed_edit" and reason in response["result"].get("Err", ""), response

        notes = first / "notes.txt"
        notes.write_text("Owner is reviewing the workspace.\nRun checks before pushing.\n")
        notes.chmod(0o640)
        subprocess.run(["/usr/bin/xattr", "-w", "com.kraken.fixture", "preserve", notes], check=True)
        secret = second / "outside.txt"
        secret.write_text("sibling workspace\n")
        (first / "link.txt").symlink_to(secret)
        (first / "folder-link").symlink_to(second, target_is_directory=True)
        os.link(secret, first / "hardlink.txt")
        for path in ["/etc/hosts", "../beta/outside.txt", ".git/config"]:
            refused(change("read", path=path), "relative file path")
        for path in ["link.txt", "folder-link/outside.txt", "hardlink.txt"]:
            bad = change("read", path=path)
            assert "Err" in bad["result"], bad
        assert edit(second_forward, first, second_epoch, key_b, "read", path="notes.txt") == {"type": "wrong_workspace"}
        refused(edit(second_forward, second, second_epoch, key_b, "read", path="outside.txt"), "disabled")
        assert edit(loopback, first, epoch, key_b, "read", path="notes.txt") == {"type": "managed_job_denied"}

        base = approved(change("read", path="notes.txt"), "file")
        notes.write_text("A newer server edit.\n")
        refused(change("prepare", path="notes.txt", revision=base["revision"], text="Do not overwrite.\n"), "changed")
        refreshed = approved(change("read", path="notes.txt"), "file")
        proposed = approved(change("prepare", path="notes.txt", revision=refreshed["revision"],
                                   text="Waiting for approval.\n"), "preview")["edit"]
        assert "-A newer server edit." in proposed["diff"] and "+Waiting for approval." in proposed["diff"]
        notes.write_text("Another edit after review.\n")
        refused(change("approve", id=proposed["id"]), "changed")
        assert notes.read_text() == "Another edit after review.\n"
        (first / "new.txt").unlink(missing_ok=True)
        missing = approved(change("read", path="new.txt"), "file")
        assert missing["text"] is None
        create = approved(change("prepare", path="new.txt", revision=missing["revision"],
                                 text="New workspace notes.\n"), "preview")["edit"]
        assert create["create"] and not (first / "new.txt").exists()
        assert approved(change("approve", id=create["id"]), "applied")["path"] == "new.txt"
        (first / "new.txt").write_text("Later local edits.\n")
        approved(change("approve", id=create["id"]), "applied")
        assert (first / "new.txt").read_text() == "Later local edits.\n"
        missing = approved(change("read", path="collision.txt"), "file")
        collision = approved(change("prepare", path="collision.txt", revision=missing["revision"],
                                     text="I expected an empty path.\n"), "preview")["edit"]
        (first / "collision.txt").write_text("Created by another editor.\n")
        refused(change("approve", id=collision["id"]), "changed")
        assert (first / "collision.txt").read_text() == "Created by another editor.\n"

        notes.write_text("Run checks before pushing.\n")
        preview_only = output / "managed-file-edit-cancelled.png"
        native(preview_only, {"path": "notes.txt", "replacement": "Run all checks before pushing.\n",
                             "approve": False}, kind="edit")
        assert notes.read_text() == "Run checks before pushing.\n"
        native(output / "managed-file-edit-approved.png",
               {"path": "notes.txt", "replacement": "Run all checks before pushing.\n", "approve": True}, kind="edit")
        assert notes.read_text() == "Run all checks before pushing.\n"
        assert notes.stat().st_mode & 0o777 == 0o640
        assert subprocess.check_output(["/usr/bin/xattr", "-p", "com.kraken.fixture", notes]).strip() == b"preserve"
        assert not list(first.glob(".kraken-edit-*"))
        print("PASS: native Mac reviewed and applied the exact file diff. Cancel, stale content, creation collisions, link escapes, wrong keys, and duplicate approval were verified.")


if __name__ == "__main__":
    build, output = (Path(arg).resolve() for arg in sys.argv[1:])
    output.mkdir(parents=True)
    verify(build, output)
