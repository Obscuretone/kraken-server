#!/usr/bin/env python3
"""Verify a locally built kit before using it. Start no services."""
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parent
TAG = "v0.1.0-alpha.1"


def require(ok, message):
    if not ok:
        raise ValueError(message)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def inventory(root):
    files = {}
    for path in root.rglob("*"):
        name = path.relative_to(root).as_posix()
        require(not path.is_symlink(), f"Unexpected symbolic link at {name}")
        if path.is_dir() or name == "SHA256SUMS" or path.name == ".DS_Store":
            continue
        require(path.is_file(), f"Unexpected file type at {name}")
        files[name] = digest(path)
    return files


def checksums(files):
    # Sort by the full relative POSIX string. Path objects order directory
    # components separately, which differs for edge/ and edge-templates/.
    return "".join(f"{files[name]}  {name}\n" for name in sorted(files))


def main():
    sums = ROOT / "SHA256SUMS"
    require(sums.is_file() and not sums.is_symlink(), "Missing kit checksums")
    files = inventory(ROOT)
    require(sums.read_text() == checksums(files),
            "Kit contents changed. Build into a new directory from verified source.")
    manifest = (ROOT / "manifest.json").read_bytes()
    data = json.loads(manifest)
    require(data["candidate"] == TAG and data["audience"] == "self-hosted-source-alpha", "Wrong alpha")
    require(set(data["repositories"]) == {"kraken-mac", "kraken-relay", "kraken-server", "kraken-iphone"}
            and all(re.fullmatch("[0-9a-f]{40}", pin) for pin in data["repositories"].values()), "Invalid pins")
    kind = {("Darwin", "arm64"): "native", ("Linux", "x86_64"): "linux"}.get((platform.system(), platform.machine()))
    require(kind, "Choose an Apple Silicon Mac or x86-64 Linux host")
    require((ROOT / kind / "source.json").read_bytes() == manifest, "Component manifest mismatch")
    require(files["kraken-link"] == data["bindings"]["linker_sha256"], "Wrong pairing tool")
    require(files["edge/protobuf.mjs"] == data["bindings"]["web_sha256"], "Wrong web codec")
    for name in ("kraken-link", kind + "/kraken-server", kind + "/kraken-sync-dev"):
        require(os.access(ROOT / name, os.X_OK), f"Missing executable {name}")
    app = ROOT / "Kraken Alpha.app"
    if app.exists():
        require(kind == "native", "Unexpected Mac app")
        subprocess.run(["/usr/bin/codesign", "--verify", "--strict", app], check=True)
    print(f"PASS  {TAG}  |  {len(files)} local files, matched manifests and {kind} binaries")
    print("Checksums detect changes since build. Confirm the source separately.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError, TypeError, subprocess.CalledProcessError) as error:
        sys.exit(f"Kit verification failed: {error}")
