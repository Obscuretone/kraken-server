"""Exercise kit inventory ordering and tamper detection. Requires no application build."""
from pathlib import Path
import hashlib
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from verify import checksums, inventory


def main():
    with tempfile.TemporaryDirectory(prefix="kraken-check-") as folder:
        root = Path(folder)
        names = ["edge/index.html", "edge-templates/site.conf", "edge/style.css", "Kraken Alpha.app/a"]
        for name in names:
            file = root / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(name.encode())
        expected = "".join(f"{hashlib.sha256(n.encode()).hexdigest()}  {n}\n" for n in sorted(names))
        assert checksums(inventory(root)) == expected
        (root / "SHA256SUMS").write_text(expected)
        (root / ".DS_Store").write_bytes(b"")
        assert checksums(inventory(root)) == expected
        (root / "edge/style.css").write_text("new content")
        assert checksums(inventory(root)) != expected
        (root / "alias").symlink_to("edge/index.html")
        try:
            inventory(root)
        except ValueError:
            pass
        else:
            raise AssertionError("A symlink was accepted")
    print("PASS  Nested paths, spaces, consistent checksum order, modified files and unexpected links")


if __name__ == "__main__":
    main()
