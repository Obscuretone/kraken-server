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
TAG = "v0.1.0-alpha.2"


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


def check_edge(templates):
    """Reject a stale transport in either a source checkout or a built kit."""
    for item in templates.rglob("*"):
        relative = item.relative_to(templates).as_posix().lower()
        require(not item.is_symlink(), f"Unexpected template symlink at {item}")
        require("ssh" not in relative and "kraken-web-relay" not in relative,
                "Remove the obsolete forwarding templates")
        if item.is_file() and item.name != ".DS_Store":
            require(not re.search(r"(?i)\b(?:ssh|sshd|autossh)\b|kraken-web-relay", item.read_text()),
                    f"Unsupported transport in {relative}")
    site = (templates / "kraken-web-edge.nginx.conf").read_text()
    include = (templates / "kraken-web-edge.nginx-mac.conf").read_text()
    rule = (templates / "kraken-gateway.tmpfiles.conf").read_text()
    blocks = re.findall(r"upstream\s+(\S+)\s*\{([^}]*)\}", site)
    require([(name, body.strip()) for name, body in blocks] == [
        ("kraken_local_gateway", "server unix:/run/kraken-gateway/gateway.sock;")
    ], "Use only the same-host gateway socket")
    # Match the reviewed template, including every local sign-in route.
    auth = "http://127.0.0.1:8790"
    local = "http://kraken_local_gateway"
    routes = [auth + "/oauth2/auth", auth + "$kraken_sign_out_path", auth, local, local]
    proxy = re.compile(r"\bproxy_pass\s+([^;]+);")
    require(proxy.findall(site) == routes and proxy.findall(include) == [local]
            and site.count("include /etc/kraken-ntka/nginx-edge-mac.conf;") == 2,
            "Use the matched local gateway routes.")
    require("d /run/kraken-gateway 2710 kraken-gateway www-data -" in rule.splitlines(),
            "Check the protected gateway directory")


def main():
    sums = ROOT / "SHA256SUMS"
    require(sums.is_file() and not sums.is_symlink(), "Missing kit checksums")
    check_edge(ROOT / "edge-templates")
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
