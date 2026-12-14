"""Shared test utilities. Only the owner tests use local IPC. AppKit pairs over TLS."""
import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import time


def run_fixture(verify):
    parser = argparse.ArgumentParser(description="Run the checks using disposable local owners.")
    parser.add_argument("build", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--owner-only", action="store_true", help="Run the server checks without launching AppKit.")
    args = parser.parse_args()
    args.output.mkdir(parents=True)
    verify(args.build.resolve(), args.output.resolve(), args.owner_only)


def wait_paired(owner, log):
    wait(lambda: "Kraken Protobuf listening" in log.read_text(), owner, "paired owner")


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


def git(folder, *args, env=None):
    return subprocess.check_output(["/usr/bin/git", "-c", "core.hooksPath=/dev/null",
                                    "-c", "commit.gpgsign=false", "-C", folder, *args], text=True, env=env)


def init(folder):
    git(folder, "init", "-q", "-b", "fixture-main")
    git(folder, "config", "user.name", "Kraken fixture")
    git(folder, "config", "user.email", "kraken-fixture@example.test")
