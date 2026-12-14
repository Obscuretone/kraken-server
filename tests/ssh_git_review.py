#!/usr/bin/env python3
"""Exercise Git reviews and index updates through a throwaway OpenSSH workspace owner."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import plistlib
import shlex
import socket
import subprocess
import sys
import tempfile

from ssh_workspace import configure_ssh, request, start, wait


def git(folder, *args, env=None):
    return subprocess.check_output(["/usr/bin/git", "-c", "core.hooksPath=/dev/null",
                                    "-c", "commit.gpgsign=false", "-C", folder, *args], text=True, env=env)


def init(folder):
    git(folder, "init", "-q", "-b", "fixture-main")
    git(folder, "config", "user.name", "Kraken fixture")
    git(folder, "config", "user.email", "kraken-fixture@example.test")


def workspace_request(socket_path, workspace, epoch, scope="unstaged", selected=None, update=None, stamp=None):
    return request(socket_path, "git_review", engine=epoch, query={
        "workspace": str(workspace), "scope": scope, "selected": selected,
        "update_index": update, "reviewed": stamp,
    })


def review(socket_path, workspace, epoch, **kwargs):
    response = workspace_request(socket_path, workspace, epoch, **kwargs)
    assert response["type"] == "git_review" and "Ok" in response["result"], response
    return response["result"]["Ok"]


def verify(build, output):
    tests = Path(__file__).resolve().parent
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kr-git-")))
        remote = root / "owner-repo"
        project = remote / "project"
        project.mkdir(parents=True)
        local = root / "mac-repo"
        local.mkdir()
        init(remote)
        init(local)
        seed = "".join(f"row {i}\n" for i in range(1, 45))
        (project / "review.txt").write_text(seed)
        (project / "unrelated.txt").write_text("original\n")
        (project / "gated.txt").write_text("original\n")
        (project / ".gitattributes").write_text("gated.txt filter=fixture\n")
        (project / "remove.txt").write_text("tracked before deletion\n")
        (remote / "outside.txt").write_text("original\n")
        (local / "review.txt").write_text("original local contents\n")
        for checkout in [remote, local]:
            git(checkout, "add", ".")
            git(checkout, "commit", "-qm", "Fixture seed")
        (local / "review.txt").write_text("LOCAL-MAC-GIT-DIFF\n")
        (remote / "outside.txt").write_text("outside the workspace\n")
        source = seed.replace("row 2\n", "REMOTE-OWNER-GIT-DIFF\n").replace("row 39\n", "remote second hunk\n")
        (project / "review.txt").write_text(source)
        (project / "unrelated.txt").write_text("separate staged change\n")

        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        configure_ssh(root, port)
        config = root / "git-ssh"
        config.write_text("\n".join(line for line in (root / "trusted").read_text().splitlines()
                                    if "LocalForward " not in line) + "\n")
        env = {var: os.environ[var] for var in ("PATH", "TMPDIR", "LANG") if var in os.environ}
        mac_git = dict(env, GIT_DIR=str(local / ".git"), GIT_WORK_TREE=str(local))
        assert "LOCAL-MAC-GIT-DIFF" in git(project, "diff", "--", env=mac_git)
        local_before = git(local, "status", "--porcelain=v1")
        socket_path = root / "owner.sock"
        owner = start(stack, [build / "kraken-server", "--workspace", project,
                              "--control-socket", socket_path, "--codex", tests / "fake_server.py",
                              "--claude", "/usr/bin/false"], output / "owner.log", cwd=root, env=mac_git)
        wait(socket_path.exists, owner, "owner socket")
        epoch = request(socket_path, "owner_hello", workspace=str(project))["engine"]
        daemon = start(stack, ["/usr/sbin/sshd", "-D", "-e", "-f", root / "sshd"], output / "ssh.log")
        wait(lambda: "Server listening" in (output / "ssh.log").read_text(), daemon, "SSH server")
        forward = root / "forward.sock"
        viewer = start(stack, ["/usr/bin/ssh", "-N", "-T", "-F", config, "-L", f"{forward}:{socket_path}",
                               "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
                               "-o", "UpdateHostKeys=no", "-o", "ExitOnForwardFailure=yes",
                               "-o", "StreamLocalBindMask=0177", "fixture-ssh"], output / "viewer.log")
        wait(forward.exists, viewer, "private SSH forward")

        status = request(forward, "git_status", engine=epoch, workspace=str(project))
        assert "review.txt" in status["result"]["Ok"] and "outside.txt" not in status["result"]["Ok"], status
        assert request(forward, "git_status", engine=epoch, workspace=str(remote)) == {"type": "wrong_workspace"}
        assert request(forward, "git_status", engine="stale-owner", workspace=str(project)) == {"type": "engine_changed"}
        original = review(forward, project, epoch, selected="review.txt")
        assert "REMOTE-OWNER-GIT-DIFF" in original["patch"] and "LOCAL-MAC-GIT-DIFF" not in original["patch"]
        assert len(original["hunks"]) == 2
        assert all(file["path"] != "outside.txt" for file in original["files"])
        escaped = workspace_request(forward, project, epoch, selected="../outside.txt",
                                    update="file", stamp=original["reviewed"])
        assert "Select an in-workspace file" in escaped["result"]["Err"], escaped
        git(remote, "add", "--", "project/unrelated.txt")
        review(forward, project, epoch, selected="review.txt",
               update={"hunk": {"index": 1, "preview": original["patch"]}}, stamp=original["reviewed"])
        assert "remote second hunk" in git(remote, "show", ":project/review.txt")
        assert "REMOTE-OWNER-GIT-DIFF" not in git(remote, "show", ":project/review.txt")
        assert git(remote, "show", ":project/unrelated.txt") == "separate staged change\n"
        staged_hunk = review(forward, project, epoch, scope="staged", selected="review.txt")
        review(forward, project, epoch, scope="staged", selected="review.txt",
               update={"hunk": {"index": 0, "preview": staged_hunk["patch"]}}, stamp=staged_hunk["reviewed"])
        assert git(remote, "show", ":project/review.txt") == seed
        assert (project / "review.txt").read_text() == source

        first = review(forward, project, epoch, selected="review.txt")
        git(remote, "switch", "-qc", "same-commit-branch")
        stale = workspace_request(forward, project, epoch, selected="review.txt", update="file", stamp=first["reviewed"])
        assert "changed. Refresh" in stale["result"]["Err"], stale
        current = review(forward, project, epoch, selected="review.txt")
        index_lock = remote / ".git/index.lock"
        index_lock.touch(exist_ok=False)
        try:
            busy = workspace_request(forward, project, epoch, selected="review.txt", update="file", stamp=current["reviewed"])
            assert "Git is updating" in busy["result"]["Err"]
        finally:
            index_lock.unlink()
        review(forward, project, epoch, selected="review.txt", update="file", stamp=current["reviewed"])
        assert git(remote, "show", ":project/review.txt") == source
        staged = review(forward, project, epoch, scope="staged", selected="review.txt")
        working = source + "edited after the staged preview\n"
        (project / "review.txt").write_text(working)
        review(forward, project, epoch, scope="staged", selected="review.txt", update="file", stamp=staged["reviewed"])
        assert git(remote, "show", ":project/review.txt") == seed
        assert (project / "review.txt").read_text() == working
        assert git(remote, "show", ":project/unrelated.txt") == "separate staged change\n"
        assert git(local, "status", "--porcelain=v1") == local_before
        assert git(local, "show", ":review.txt") == "original local contents\n"
        print("PASS: scoped status and diffs, file and hunk updates, stale branch refusal, and preservation of unrelated changes.")

        binary_path = project / "build[1].bin"
        binary_path.write_bytes(b"\x00binary edit\x00")
        binary_path.chmod(0o755)
        link = project / "remote-link"
        link.symlink_to("../outside.txt")
        removed = project / "remove.txt"
        removed.unlink()
        for changed, mode in [(binary_path, "100755"), (link, "120000"), (removed, None)]:
            path = changed.name
            state = review(forward, project, epoch, selected=path)
            review(forward, project, epoch, selected=path, update="file", stamp=state["reviewed"])
            entry = git(remote, "--literal-pathspecs", "ls-files", "--stage", "--", f"project/{path}")
            assert entry.startswith(mode) if mode is not None else not entry, entry
            state = review(forward, project, epoch, scope="staged", selected=path)
            review(forward, project, epoch, scope="staged", selected=path, update="file", stamp=state["reviewed"])
        assert binary_path.read_bytes() == b"\x00binary edit\x00"
        assert os.readlink(link) == "../outside.txt"
        assert not removed.exists() and git(remote, "show", ":project/remove.txt") == "tracked before deletion\n"
        binary_path.unlink()
        link.unlink()
        removed.write_text("tracked before deletion\n")
        print("PASS: whole-file operations preserve executable binary contents, symlinks and unstaged deletions.")

        gate = root / "filter.py"
        entered, release = root / "entered", root / "release"
        gate.write_text(
            "import os, pathlib, sys, time\n"
            "data = sys.stdin.buffer.read()\n"
            "if '.kraken-index-' in os.environ.get('GIT_INDEX_FILE', ''):\n"
            f"    pathlib.Path({str(entered)!r}).touch()\n"
            f"    until = pathlib.Path({str(release)!r})\n"
            "    deadline = time.monotonic() + 4\n"
            "    while not until.exists() and time.monotonic() < deadline:\n"
            "        time.sleep(0.02)\n"
            "sys.stdout.buffer.write(data)\n"
        )
        git(remote, "config", "filter.fixture.clean", shlex.join([sys.executable, str(gate)]))
        git(remote, "config", "filter.fixture.required", "true")
        for disconnect in (False, True):
            entered.unlink(missing_ok=True)
            release.unlink(missing_ok=True)
            (project / "gated.txt").write_text("reviewed gated edit\n")
            sealed = review(forward, project, epoch, selected="gated.txt")
            operation = {"version": 1, "operation": {"type": "git_review", "engine": epoch, "query": {
                "workspace": str(project), "scope": "unstaged", "selected": "gated.txt",
                "update_index": "file", "reviewed": sealed["reviewed"],
            }}}
            with socket.socket(socket.AF_UNIX) as peer:
                peer.settimeout(8)
                peer.connect(str(forward))
                peer.sendall(json.dumps(operation).encode() + b"\n")
                wait(entered.exists, owner, "Git mutation holding its shadow index")
                assert index_lock.is_file()
                if disconnect:
                    peer.shutdown(socket.SHUT_RDWR)
                else:
                    (project / "gated.txt").write_text("concurrent worktree edit\n")
                release.touch()
                if not disconnect:
                    with peer.makefile("rb") as response:
                        refused = json.loads(response.readline())
                    assert "changed. Refresh" in refused["result"]["Err"], refused
            wait(lambda: not index_lock.exists(), owner, "Git index lock released")
            assert git(remote, "show", ":project/gated.txt") == "original\n"
            assert git(remote, "show", ":project/unrelated.txt") == "separate staged change\n"
        (project / "gated.txt").write_text("original\n")
        print("PASS: a concurrent working-tree edit and a disconnected reviewer both prevented publication.")

        binary = build / "kraken"
        if not os.environ.get("KRAKEN_SSH_GIT_UNBUNDLED"):
            app = root / "Kraken Git Fixture.app"
            binary = app / "Contents/MacOS/kraken"
            binary.parent.mkdir(parents=True)
            (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
                "CFBundleExecutable": "kraken", "CFBundleIdentifier": "com.kraken.ssh-git-fixture",
                "CFBundleName": "Kraken Git Fixture", "CFBundlePackageType": "APPL",
            }))
            subprocess.run(["/bin/cp", "-c", build / "kraken", binary], check=True)
            subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
        sandbox = ["/usr/bin/sandbox-exec", "-p",
                   f'(version 1)(allow default)(deny file-read-data (subpath "{remote}"))']
        denied = subprocess.run([*sandbox, "/bin/cat", project / "review.txt"], capture_output=True)
        assert denied.returncode != 0 and b"Operation not permitted" in denied.stderr
        picture = output / "ssh-git-review.png"
        result = subprocess.run([*sandbox, binary, "--ssh-host", "fixture-ssh", "--ssh-config", config,
                                 "--workspace", project, "--owner-socket", socket_path, "--snapshot", picture],
                                env=dict(mac_git, CODEX_CLIENT_VISUAL_FIXTURE="1",
                                         CODEX_CLIENT_SNAPSHOT_VIEW="ssh-git-review",
                                         CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark"),
                                capture_output=True, text=True, timeout=28)
        (output / "native-viewer.log").write_text(result.stderr)
        assert result.returncode == 0 and picture.is_file(), result.stderr
        print("PASS: AppKit showed the SSH owner and its verified diff while Mac Git saw a different repository.")

        managed_socket = root / "managed.sock"
        managed_owner = start(stack, [build / "kraken-server", "--workspace", project, "--managed-workspace",
                                      "--control-socket", managed_socket, "--codex", tests / "fake_server.py",
                                      "--claude", "/usr/bin/false"], output / "managed-owner.log", cwd=root, env=mac_git)
        wait(managed_socket.exists, managed_owner, "managed workspace owner socket")
        managed_forward = root / "managed-forward.sock"
        inspector = start(stack, ["/usr/bin/ssh", "-N", "-T", "-F", config,
                                  "-L", f"{managed_forward}:{managed_socket}", "-o", "BatchMode=yes",
                                  "-o", "StrictHostKeyChecking=yes", "-o", "ExitOnForwardFailure=yes",
                                  "-o", "StreamLocalBindMask=0177", "fixture-ssh"], output / "managed-forward.log")
        wait(managed_forward.exists, inspector, "managed SSH forward")
        identity = request(managed_forward, "owner_hello", workspace=str(project))
        assert identity["type"] == "inspection_owner", identity
        engine = identity["engine"]
        rpc = lambda kind, **params: request(managed_forward, kind, engine=engine, **params)
        denied = {"type": "inspection_only"}
        assert rpc("open_terminal", workspace=str(project), rows=24, cols=80) == denied
        assert rpc("workspace_transfer", workspace=str(project), transfer={"step": "inspect"}) == denied
        assert rpc("check_codex_chat_source", workspace=str(project),
                   thread="b985f368-63d9-4430-b703-8f0145e3220f") == denied
        assert rpc("owner_accounts", workspace=str(project), codex_request=None, claude_request=None) == denied
        assert rpc("create", workspace=str(project), request_id="unused", vendor="openai") == denied
        preview = rpc("read_workspace_file", workspace=str(project), reference={"path": "review.txt", "line": None})
        assert "REMOTE-OWNER-GIT-DIFF" in preview["result"]["Ok"]["text"], preview
        file_outside = rpc("read_workspace_file", workspace=str(project), reference={"path": "../outside.txt", "line": None})
        assert "Err" in file_outside["result"], file_outside
        assert rpc("git_status", workspace=str(remote)) == {"type": "wrong_workspace"}
        inspected = review(managed_forward, project, engine, selected="review.txt")
        query = {"workspace": str(project), "scope": "unstaged", "selected": "review.txt",
                 "update_index": "file", "reviewed": inspected["reviewed"]}
        assert rpc("git_review", query=query) == denied
        assert rpc("apply_reviewed_git", query=dict(query, reviewed=None)) == denied
        assert rpc("apply_reviewed_git", query=dict(query, workspace=str(remote))) == {"type": "wrong_workspace"}
        assert request(managed_forward, "apply_reviewed_git", engine="stale", query=query) == {"type": "engine_changed"}
        before_index = git(remote, "show", ":project/review.txt")
        working = (project / "review.txt").read_text()
        newer = working + "new edit after review\n"
        (project / "review.txt").write_text(newer)
        stale = rpc("apply_reviewed_git", query=query)
        assert "changed. Refresh" in stale["result"]["Err"], stale
        assert git(remote, "show", ":project/review.txt") == before_index
        fresh = review(managed_forward, project, engine, selected="review.txt")
        staged = rpc("apply_reviewed_git", query=dict(query, reviewed=fresh["reviewed"]))
        assert "Ok" in staged["result"], staged
        assert git(remote, "show", ":project/review.txt") == newer
        assert (project / "review.txt").read_text() == newer
        staged_review = review(managed_forward, project, engine, scope="staged", selected="review.txt")
        undone = rpc("apply_reviewed_git", query=dict(query, scope="staged", reviewed=staged_review["reviewed"]))
        assert "Ok" in undone["result"] and git(remote, "show", ":project/review.txt") == before_index, undone
        assert (project / "review.txt").read_text() == newer
        for name, data in [("binary.bin", b"\0binary"), ("long.txt", b"line\n" * 20_000),
                           ("control.txt", b"color\x1b[31m\n")]:
            candidate = project / name
            candidate.write_bytes(data)
            incomplete = review(managed_forward, project, engine, selected=name)
            assert incomplete.get("reviewed") is None, incomplete["patch"][:300]
            refused = rpc("apply_reviewed_git", query=dict(query, selected=name, reviewed="f" * 64))
            assert "complete text diff" in refused["result"]["Err"], refused
            assert not git(remote, "ls-files", "--", f"project/{name}")
            candidate.unlink()
        print("PASS: managed scope allowed inspection and exact reviewed Git changes, and refused direct writes, shell, account access and stale reviews.")

        picture = output / "managed-git-review.png"
        result = subprocess.run([*sandbox, binary, "--ssh-host", "fixture-ssh", "--ssh-config", config,
                                 "--workspace", project, "--owner-socket", managed_socket, "--snapshot", picture],
                                env=dict(mac_git, CODEX_CLIENT_VISUAL_FIXTURE="1",
                                         CODEX_CLIENT_SNAPSHOT_VIEW="ssh-git-review",
                                         CODEX_CLIENT_SNAPSHOT_APPEARANCE="dark"),
                                capture_output=True, text=True, timeout=28)
        (output / "managed-native-viewer.log").write_text(result.stderr)
        assert result.returncode == 0 and picture.is_file(), result.stderr
        assert picture.with_suffix(".approval.png").is_file(), result.stderr
        assert request(managed_forward, "owner_hello", workspace=str(project)) == identity
        assert git(remote, "show", ":project/review.txt") == before_index
        print("PASS: AppKit identified the inspection connection, disabled direct controls and rendered the approval for the exact remote diff.")


if __name__ == "__main__":
    build, destination = (Path(arg).resolve() for arg in sys.argv[1:])
    destination.mkdir(parents=True)
    verify(build, destination)
