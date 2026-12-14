"""Exercise join with private temporary profiles and a fake helper. No network or real credentials."""
import base64
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch

LINK = Path(__file__).resolve().parents[1] / "kraken-link"
PIN = "ab" * 32
ROUTE = {"installation_id": "a" * 32, "endpoint": "wss://example.invalid/v1/socket",
         "pin": list(bytes.fromhex(PIN))}
TOKEN = "b" * 64 + ".test-secret"


class JoinRecovery(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="kraken join ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.link = self.root / "link"
        self.invite = self.root / "invite"
        self.helper = self.root / "kraken-server"
        self.issue("first")

    def issue(self, name):
        raw = json.dumps({"route": ROUTE, "workspace": "/lab", "invite": name}).encode()
        self.code = "kraken1:" + base64.urlsafe_b64encode(raw).decode().rstrip("=")
        self.invite.write_text(self.code)
        self.invite.chmod(0o600)

    def helper_script(self, body):
        self.helper.write_text(
            "#!/usr/bin/env python3\nimport sys, json\nfrom pathlib import Path\n"
            "assert len(sys.argv) == 3 and sys.argv[1] == '--pair-with'\n"
            "folder = Path(sys.argv[2])\n"
            "code = sys.stdin.readline().strip()\n"
            "assert code.startswith('kraken1:')\n" + body)
        self.helper.chmod(0o700)

    def invoke(self, path, pin=PIN, success=False):
        result = subprocess.run([sys.executable, "-B", LINK, "--binaries", self.root, "join", path,
                                 "--pin", pin, "--file", self.invite], text=True, capture_output=True,
                                stdin=subprocess.DEVNULL, timeout=10)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode == 0, success)
        self.assertFalse(self.code in output or TOKEN in output or "Traceback" in output)
        return output

    def test_cancel_before_contact_and_interrupt_after_dispatch(self):
        join = runpy.run_path(str(LINK))["join"]
        args = SimpleNamespace(action="join", profile=self.link, binaries=self.root)
        with patch.dict(join.__globals__, invitation=Mock(side_effect=KeyboardInterrupt)):
            with self.assertRaisesRegex(ValueError, "before contacting"):
                join(args)
        self.assertFalse(self.link.exists())
        self.helper_script("raise AssertionError('should not execute')\n")
        for index, error in enumerate((KeyboardInterrupt(), subprocess.TimeoutExpired("fake", 1))):
            args.profile = self.root / f"partial {index}"
            with patch.dict(join.__globals__, invitation=lambda _: (self.code, ROUTE, "/lab"),
                            run=Mock(side_effect=error)):
                with self.assertRaisesRegex(ValueError, "fresh invitation"):
                    join(args)
            self.assertTrue(args.profile.is_dir())

    def test_refuse_existing_paths_and_wrong_pin_before_redemption(self):
        self.helper_script("raise AssertionError('should not execute')\n")
        self.assertIn("Fingerprint mismatch", self.invoke(self.link, pin="0" * 64))
        self.assertFalse(self.link.exists())
        self.link.mkdir()
        saved = self.link / "profile.json"
        saved.write_bytes(b"keep")
        alias = self.root / "alias"
        alias.symlink_to(self.link)
        dangling = self.root / "dangling"
        dangling.symlink_to(self.root / "missing")
        self.invite.unlink()  # A preflight refusal must not even try to read the invitation.
        for path in (self.link, saved, alias, dangling):
            self.assertIn("Choose a new directory", self.invoke(path))
        self.assertTrue(dangling.is_symlink() and alias.is_symlink())
        self.assertEqual(saved.read_bytes(), b"keep")
        self.assertFalse((self.root / "missing").exists())

    def test_failed_attempt_then_new_invitation(self):
        self.helper_script("print(code, file=sys.stderr)\nsys.exit(3)\n")
        failure = self.invoke(self.link)
        for fragment in ('devices "$O"', 'disown "$O"', "fresh invitation", "new link directory"):
            self.assertIn(fragment, failure)
        self.assertEqual(list(self.link.iterdir()), [])
        self.assertIn("Choose a new directory", self.invoke(self.link))

        write_key = ("folder.mkdir()\nkey = folder / 'key.json'\n"
                     f"key.write_text(json.dumps({{'token': {TOKEN!r}}}))\n")
        self.helper_script(write_key + "print(key.read_text(), file=sys.stderr)\nprint('partial')\n")
        partial = self.root / "partial"
        self.assertIn("Could not confirm pairing", self.invoke(partial))
        key = partial / "credentials/key.json"
        self.assertFalse((partial / "profile.json").exists())
        self.assertEqual(json.loads(key.read_text())["token"], TOKEN)

        self.issue("replacement")
        self.helper_script(write_key + "print(json.dumps({'installation_id': 'a' * 32, "
                           "'workspace': '/lab', 'config': str(key)}))\n")
        fresh = self.root / "retry"
        self.assertIn("Paired via pinned TLS", self.invoke(fresh, success=True))
        profile = fresh / "profile.json"
        self.assertEqual(json.loads(profile.read_text())["device"], TOKEN.split(".")[0])
        for path in (key, profile, fresh, fresh / "credentials/key.json"):
            self.assertEqual(path.stat().st_mode & 0o077, 0)
        self.assertEqual(list(self.link.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
