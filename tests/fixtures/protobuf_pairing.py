"""Create a disposable local TLS pairing. The fixture never uses SSH."""
import json
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import uuid


def prepare(root):
    root.mkdir(mode=0o700)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    installation = str(uuid.uuid4())
    token = root / "token"
    token.write_text(secrets.token_hex(32) + "\n")
    token.chmod(0o600)
    # CA:TRUE and a SAN for another address, the pin alone must decide.
    (root / "cert.cnf").write_text(
        "[req]\ndistinguished_name=dn\nx509_extensions=extensions\nprompt=no\n"
        "[dn]\nCN=Kraken Fixture\n[extensions]\nbasicConstraints=critical,CA:TRUE\nsubjectAltName=IP:192.0.2.1\n"
    )

    def generate(name):
        certificate, key = root / f"{name}.pem", root / f"{name}-key.pem"
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-config",
                        root / "cert.cnf", "-keyout", key, "-out", certificate], check=True, capture_output=True)
        key.chmod(0o600)
        return certificate, key

    certificate, key = generate("certificate")
    other_certificate, _ = generate("other")
    viewer = {"endpoint": f"wss://127.0.0.1:{port}/v1/socket", "installation_id": installation,
              "certificate": str(certificate), "token_file": str(token)}
    (root / "viewer.json").write_text(json.dumps(viewer))
    (root / "other-address.json").write_text(json.dumps(viewer | {"endpoint": f"wss://localhost:{port}/v1/socket"}))
    wrong_token = root / "wrong.token"
    wrong_token.write_text(secrets.token_hex(32) + "\n")
    wrong_token.chmod(0o600)
    bad_pairings = {
        "wrong-token": {"token_file": str(wrong_token)},
        "wrong-identity": {"installation_id": str(uuid.uuid4())},
        "wrong-certificate": {"certificate": str(other_certificate)},
        "plaintext": {"endpoint": f"ws://127.0.0.1:{port}/v1/socket"},
    }
    for name, override in bad_pairings.items():
        (root / f"{name}.json").write_text(json.dumps(viewer | override))
    (root / "server.json").write_text(json.dumps({
        "bind": f"127.0.0.1:{port}", "installation_id": installation,
        "certificate": str(certificate), "private_key": str(key), "token_file": str(token),
    }))
    return root / "viewer.json", installation


if __name__ == "__main__":
    prepare(Path(sys.argv[1]))
