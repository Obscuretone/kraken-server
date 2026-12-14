#!/usr/bin/env python3
"""Verify or build a matched, source-only Kraken alpha. Never installs or starts a service."""
import argparse
import hashlib
import json
from pathlib import Path
import os
import platform
import plistlib
import re
import shutil
import subprocess
import tempfile
import sys
import tomllib

from linking.verify import check_edge, checksums, inventory

TAG = "v0.1.0-alpha.2"
ROOT = Path(__file__).resolve().parent.parent
REPOS = {part: ROOT / ("kraken-" + part) for part in ("server", "relay", "mac", "iphone")}
SERVER = Path(__file__).resolve().parent
IOS = REPOS["iphone"] / "ios"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check_transport(server, relay):
    """Catch obsolete connection instructions and executable helper paths before packaging."""
    import ast

    for path in [server / "linking/kraken-link", *(server / "tests").rglob("*.py")]:
        require(not path.name.startswith("ssh_"), f"Retired transport fixture: {path.name}")
        # Match literal executable names, not sandbox policies denying those executables.
        names = {node.value for node in ast.walk(ast.parse(path.read_text()))
                 if isinstance(node, ast.Constant) and isinstance(node.value, str)}
        require(not any(re.fullmatch(r"(?:.*/)?(?:ssh|sshd|autossh|ssh-keygen|scp|sftp)|--ssh-(?:host|config)", name)
                        for name in names), f"Unexpected SSH dependency in {path.name}")
    page = (relay / "web/sync/app.js").read_text()
    require(not re.search(r"(?i)\b(?:ssh|autossh)\b", page), "Remove SSH guidance from the web client")


def clean_head(repo):
    require(Path(git(repo, "rev-parse", "--show-toplevel")).resolve() == repo,
            f"{repo.name} is missing or uninitialized")
    require(not git(repo, "status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"),
            f"{repo.name} has uncommitted changes or a mismatched submodule")
    return git(repo, "rev-parse", "HEAD")


def contract():
    # Commands inside Protobuf Struct can change without changing the envelope.
    return {
        "subprotocol": "kraken.protobuf.v1",
        "hosted_enrollment": "ntka+approved-device-v2",
        "hosted_first_command": "identify_frontend",
        "frame_sha256": sha(SERVER / "proto/kraken/sync/v1/frame.proto"),
        "commands_sha256": sha(SERVER / "src/client_protocol.rs"),
        "owner_sha256": sha(SERVER / "src/sync_proto_owner.rs"),
    }


def snapshot(heads, use_git):
    require(set(heads) == set(REPOS) and all(re.fullmatch("[0-9a-f]{40}", h) for h in heads.values()),
            "Expected a revision for each of the four repositories")
    for part in ("mac", "relay"):
        repo = REPOS[part]
        if use_git:
            pin = git(repo, "rev-parse", "HEAD:engine")
            require(pin == heads["server"] == clean_head(repo / "engine"), f"{part} needs the pinned engine")
            require(git(repo, "config", "-f", ".gitmodules", "submodule.engine.url") == "../kraken-server",
                    f"{part} must use the sibling server repository")
        else:
            require(source_files(repo / "engine") == source_files(SERVER), f"{part} engine differs from server")
        cargo = tomllib.loads((repo / "Cargo.toml").read_text())
        require(cargo["dependencies"]["kraken"]["path"] == "engine", f"{part} must build its pinned engine")
    check_edge(REPOS["relay"] / "deploy")
    check_transport(REPOS["server"], REPOS["relay"])
    wire = contract()
    require(json.loads((REPOS["iphone"] / "protocol.lock.json").read_text()) == wire,
            "iPhone protocol lock differs. Review the contract and generated bindings before updating it.")
    swift = json.loads((IOS / "Package.resolved").read_text())["pins"]
    device = IOS / "Kraken.xcodeproj/project.xcworkspace/xcshareddata/swiftpm/Package.resolved"
    require(swift == json.loads(device.read_text())["pins"], "Xcode and Swift test pins differ")
    return {
        "format": 1, "candidate": TAG, "audience": "self-hosted-source-alpha",
        "repositories": {"kraken-" + key: value for key, value in heads.items()},
        "protocol": wire,
        "bindings": {
            "swift_sha256": sha(IOS / "Kraken/frame.pb.swift"),
            "web_sha256": sha(REPOS["relay"] / "web/sync/protobuf.mjs"),
            "gateway_devices_sha256": sha(SERVER / "src/device_access.rs"),
            "linker_sha256": sha(SERVER / "linking/kraken-link"),
        },
    }


def source_files(root):
    result = {}
    ignored = {"target", "node_modules", "xcuserdata", ".build", "__pycache__", "DerivedData"}
    for folder, dirs, files in os.walk(root):
        dirs[:] = [item for item in dirs if item not in ignored]
        for item in dirs + files:
            p = Path(folder) / item
            require(not p.is_symlink(), f"Unexpected symlink in the ZIP at {p}")
        for name in files:
            file = Path(folder) / name
            relative = file.relative_to(root).as_posix()
            if name == ".DS_Store" or relative == "SHA256SUMS":
                continue
            require(file.is_file(), f"Unexpected file type at {relative}")
            result[relative] = sha(file)
    return result


def verified():
    if not any((r / ".git").exists() for r in REPOS.values()):
        require((ROOT / "SHA256SUMS").is_file(),
                "Use the combined source archive, or clone all four repositories with submodules.")
        files = source_files(ROOT)
        require((ROOT / "SHA256SUMS").read_text() == checksums(files),
                "Source archive changed. Start with a fresh copy.")
        data = json.loads((ROOT / "manifest.json").read_text())
        heads = {part: data["repositories"][repo.name] for part, repo in REPOS.items()}
        require(snapshot(heads, False) == data, "Archive source manifest mismatch")
    else:
        heads = {part: clean_head(repo) for part, repo in REPOS.items()}
        data = snapshot(heads, True)
        ref = "refs/tags/" + TAG
        for part, repo in REPOS.items():
            require(git(repo, "cat-file", "-t", ref) == "tag", f"{part} needs the annotated tag")
            require(git(repo, "rev-parse", ref + "^{commit}") == heads[part], f"{part} differs from {ref}")
            contents = git(repo, "for-each-ref", "--format=%(contents)", ref)
            require(json.loads(contents) == data, f"{part} tag does not contain the matched manifest")
    for name, pin in sorted(data["repositories"].items()):
        print(f"PASS  {name:15} {pin}")
    print(f"PASS  {TAG}  |  source pins, protocol, Swift and JavaScript bindings", flush=True)
    return data


def compile_binary(part, binary, data, destination):
    repo = REPOS[part]
    revision = data["repositories"][repo.name]
    key = "KRAKEN_BUNDLE_REVISION" if part == "mac" else "KRAKEN_BUILD_REVISION"
    # Use Cargo's artifact path. This also works with a shared target directory.
    with tempfile.TemporaryFile(mode="w+t") as messages:
        subprocess.run(["cargo", "build", "--release", "--locked", "--bin", binary,
                        "--message-format=json-render-diagnostics"], stdout=messages,
                       env={**os.environ, key: revision}, cwd=repo, check=True)
        messages.seek(0)
        artifacts = [item["executable"] for item in map(json.loads, messages)
                     if item.get("reason") == "compiler-artifact" and item.get("executable")
                     and item["target"]["name"] == binary]
    require(len(artifacts) == 1, f"Expected one build of {binary}")
    shutil.copyfile(artifacts[0], destination)
    destination.chmod(0o700)
    require(revision.encode() in destination.read_bytes(), f"Wrong embedded revision in {binary}. Rebuild.")


def desktop(output, data):
    app = output / "Kraken Alpha.app"
    contents = app / "Contents"
    (contents / "MacOS").mkdir(parents=True)
    (contents / "Resources").mkdir()
    compile_binary("mac", "kraken", data, contents / "MacOS/kraken")
    mac = REPOS["mac"] / "macos"
    info = plistlib.loads((mac / "Info.plist").read_bytes())
    info.update(KrakenSourceRevision=data["repositories"]["kraken-mac"], CFBundleIconFile="AppIcon")
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    shutil.copyfile(mac / "icon/AppIcon.icns", contents / "Resources/AppIcon.icns")
    subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
    subprocess.run(["/usr/bin/codesign", "--verify", "--strict", app], check=True)


def build(destination, with_mac):
    kind = {("Darwin", "arm64"): "native", ("Linux", "x86_64"): "linux"}.get((platform.system(), platform.machine()))
    require(kind, "Build on Apple Silicon macOS or x86-64 Linux")
    require(not with_mac or kind == "native", "Build the desktop app on Apple Silicon macOS")
    out = destination.expanduser().absolute()
    require(not out.exists() and not out.is_symlink() and not out.resolve().is_relative_to(ROOT),
            "Choose a new kit directory outside the source tree")
    data = verified()
    payload = json.dumps(data, indent=2, sort_keys=True) + "\n"
    with tempfile.TemporaryDirectory(prefix=".kraken-build-", dir=out.parent) as temporary:
        kit = Path(temporary) / "kit"
        kit.mkdir(mode=0o700)
        binaries = kit / kind
        binaries.mkdir()
        for part, binary in (("server", "kraken-server"), ("relay", "kraken-sync-dev")):
            compile_binary(part, binary, data, binaries / binary)
        if with_mac:
            desktop(kit, data)
        (binaries / "source.json").write_text(payload)
        (kit / "manifest.json").write_text(payload)
        linking = SERVER / "linking"
        for name in ("kraken-link", "verify.py"):
            shutil.copyfile(linking / name, kit / name)
        (kit / "kraken-link").chmod(0o700)
        (kit / "tests").mkdir()
        for test in ("rehearse.py", "recover-chat.py"):
            shutil.copyfile(linking / "tests" / test, kit / "tests" / test)
        for name in ("START-HERE.md", "GATEWAY.md", "RECOVERY.md", "SECURITY.md"):
            shutil.copyfile(linking / "guides" / name, kit / name)
        relay = REPOS["relay"]
        subprocess.run(["sh", "tools/package-web-edge.sh", kit / "edge", "--owner-workspaces"],
                       cwd=relay, check=True)
        shutil.copytree(relay / "deploy", kit / "edge-templates", ignore=shutil.ignore_patterns(".DS_Store"))
        shutil.copyfile(relay / "THIRD_PARTY_NOTICES.md", kit / "THIRD_PARTY_NOTICES.md")
        shutil.copyfile(SERVER / "vendor/syntect/LICENSE.txt", kit / "SYNTECT-LICENSE.txt")
        require(verified() == data, "The sources changed during this build")
        (kit / "SHA256SUMS").write_text(checksums(inventory(kit)))
        subprocess.run([sys.executable, "-B", kit / "verify.py"], check=True)
        require(not out.exists() and not out.is_symlink(), "Destination already exists")
        kit.rename(out)
    print(f"Created {out}. Open START-HERE.md there. No service started.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    actions.add_parser("check", help="Verify all four Git tags or the combined source archive")
    actions.add_parser("manifest", help="Print the tag body for a clean maintainer checkout")
    actions.add_parser("contract", help="Print the current protocol lock for review")
    package = actions.add_parser("build", help="Build a local owner and gateway kit")
    package.add_argument("destination", type=Path)
    package.add_argument("--mac", action="store_true", help="Include a locally ad hoc signed desktop app")
    args = parser.parse_args()
    if args.action == "contract":
        print(json.dumps(contract(), indent=2, sort_keys=True))
    elif args.action == "manifest":
        print(json.dumps(snapshot({p: clean_head(repo) for p, repo in REPOS.items()}, True),
                         indent=2, sort_keys=True))
    elif args.action == "check":
        verified()
    else:
        build(args.destination, args.mac)


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, ValueError, TypeError, subprocess.CalledProcessError) as error:
        sys.exit(f"Release check failed: {error}")
