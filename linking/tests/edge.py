"""Check both listener choices, edge generation and version mismatch handling without real credentials."""
import argparse
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import uuid
from unittest.mock import patch

LINKING = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(LINKING))
from verify import check_edge, checksums, inventory


def main(relay):
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="kr-edge-") as scratch:
        root = Path(scratch).resolve()
        kit, profile, link = root / "kit", root / "gateway", root / "link"
        templates = kit / "edge-templates"
        shutil.copytree(relay / "deploy", templates)
        check_edge(templates)
        shutil.copy2(LINKING / "kraken-link", kit / "kraken-link")
        env = {"HOME": str(root), "PATH": os.environ["PATH"], "PYTHONDONTWRITEBYTECODE": "1"}
        subprocess.run(["sh", relay / "tools/package-web-edge.sh", kit / "edge", "--owner-workspaces"],
                       cwd=relay, check=True, env=env)

        def seal():
            (kit / "SHA256SUMS").write_text(checksums(inventory(kit)))

        seal()
        # From here even an installed ssh binary on PATH is unavailable.
        env["PATH"] = str(root / "unavailable")

        def run(*args, ok=True):
            result = subprocess.run([sys.executable, "-B", kit / "kraken-link", *args], capture_output=True,
                                    text=True, timeout=12, cwd=kit, env=env)
            assert (result.returncode == 0) == ok, result.stderr
            return result.stderr

        installation = str(uuid.uuid4())
        credentials = link / "credentials" / "owner.json"
        credentials.parent.mkdir(parents=True)
        credentials.write_text(json.dumps({"route": {"installation_id": installation}}))
        (link / "profile.json").write_text(json.dumps({"format": 1, "role": "link", "link": {
            "workspace": str(root / "workspace"), "installation_id": installation, "config": str(credentials)}}))
        run("gateway-init", profile, "--origin", "https://private.example.test",
            "--subject", "owner.1", "--project", "test", "Test", link)
        edge = root / "edge"
        run("edge", profile, edge, "--issuer", "https://issuer.example.test")
        assert not (edge / "etc/ssh").exists()
        assert (edge / "etc/tmpfiles.d/kraken-gateway.conf").is_file()
        nginx = (edge / "etc/nginx/conf.d/kraken.conf").read_text()
        assert "server unix:/run/kraken-gateway/gateway.sock;" in nginx
        assert "server_name private.example.test;" in nginx
        assert "kraken-web-relay" not in nginx
        for item in edge.rglob("*"):
            assert not item.is_symlink()
            assert item.stat().st_mode & 0o077 == 0
            if item.is_file() and item.is_relative_to(edge / "opt"):
                assert (profile / "proxy.key").read_bytes() not in item.read_bytes()

        tool = runpy.run_path(str(kit / "kraken-link"))
        for args in ([], ["--edge"], ["--edge", str(root / "edge.sock"), "--control"]):
            with patch.object(sys, "argv", ["kraken-link", "gateway", str(profile), *args]), \
                 patch.dict(os.environ, {"KRAKEN_SYNC_PORT": "9999", "KRAKEN_SYNC_SOCKET": "/wrong"}), \
                 patch.dict(tool["main"].__globals__, {"executable": lambda *_: "/fake/gateway"}), \
                 patch("os.execve") as execute:
                tool["main"]()
                execute.assert_called_once()
                _, argv, settings = execute.call_args.args
                assert argv == ["/fake/gateway"]
                if args:
                    expected = "/run/kraken-gateway/gateway.sock" if len(args) == 1 else args[1]
                    assert settings["KRAKEN_SYNC_SOCKET"] == expected
                    assert "KRAKEN_SYNC_PORT" not in settings
                else:
                    assert settings["KRAKEN_SYNC_PORT"] == "8789"
                    assert "KRAKEN_SYNC_SOCKET" not in settings
                assert ("KRAKEN_SYNC_APPROVAL_AUDIT" in settings) == ("--control" in args)

        def refused(message):
            output = root / "must-not-exist"
            error = run("edge", profile, output, "--issuer", "https://issuer.example.test", ok=False)
            assert message in error and (profile / "proxy.key").read_text() not in error
            assert not output.exists()

        web = kit / "edge"
        note = web / "operator-note.txt"
        note.write_text("Operator-only marker")
        refused("Unexpected edge file")
        seal()
        refused("Unexpected edge file")
        note.unlink()
        seal()
        original = (web / "app.js").read_bytes()
        (web / "app.js").write_text("changed")
        refused("Changed edge file")
        (web / "app.js").unlink()
        refused("missing")
        (web / "app.js").symlink_to(profile / "proxy.key")
        refused("symbolic link")
        (web / "app.js").unlink()
        (web / "app.js").write_bytes(original)
        alternate = root / "relocated"
        web.rename(alternate)
        web.symlink_to(alternate, target_is_directory=True)
        refused("original kit directories")
        web.unlink()
        alternate.rename(web)
        header = profile / "nginx-proxy-key.conf"
        saved = header.read_bytes()
        header.write_text("unmatched")
        refused("key and nginx header do not match")
        header.write_bytes(saved)
        include = templates / "kraken-web-edge.nginx-mac.conf"
        saved = include.read_text()
        include.write_text(saved.replace("kraken_local_gateway", "old_backend"))
        refused("Changed edge file")
        seal()
        refused("matched local gateway")
        include.write_text(saved)
        seal()
        stale = templates / "old.sshd.conf"
        stale.write_text("obsolete")
        try:
            check_edge(templates)
        except ValueError:
            pass
        else:
            raise AssertionError("Accepted a stale forwarding template")
        refused("Unexpected edge file")
        stale.unlink()
        vhost = templates / "kraken-web-edge.nginx.conf"
        original = vhost.read_text()
        for invalid in (
            original.replace("unix:/run/kraken-gateway/gateway.sock", "127.0.0.1:8800"),
            original + "\nproxy_pass http://unlisted.example.test;\n",
            original.replace("http://127.0.0.1:8790", "http://unlisted.example.test"),
        ):
            vhost.write_text(invalid)
            refused("Changed edge file")
            seal()
            refused("matched local gateway")
            try:
                check_edge(templates)
            except ValueError:
                pass
            else:
                raise AssertionError("Accepted an unexpected gateway route")
    print("PASS  Private edge, isolated listeners, rejected changed routes, key mismatch, extra files and links")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("relay", nargs="?", type=Path, default=LINKING.parents[1] / "kraken-relay")
    main(parser.parse_args().relay.resolve())
