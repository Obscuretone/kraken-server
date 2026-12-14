#!/usr/bin/env python3
"""Exercise real kubectl and managed SSH owners against a scoped Kubernetes API fixture."""

from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
from threading import Thread
from urllib.parse import parse_qs, urlsplit

from ssh_workspace import configure_ssh, request, start, wait


def private_json(path, value):
    path.touch(mode=0o600, exist_ok=False)
    path.write_text(json.dumps(value))


def verify(build, output):
    kubectl = Path(shutil.which("kubectl")).resolve()
    fixtures = Path(__file__).resolve().parent
    access = []
    subjects = {f"token-{name}": name for name in ["alpha", "beta"]}
    wrong_resource = False

    class Api(BaseHTTPRequestHandler):
        def reply(self, code, body):
            data = json.dumps(body).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def handle_request(self):
            token = self.headers.get("Authorization", "").removeprefix("Bearer ")
            project = subjects.get(token)
            path = urlsplit(self.path)
            info = {"method": self.command, "path": path.path, "project": project, "code": 403}
            access.append(info)
            if project and self.command == "POST" and path.path == "/apis/authentication.k8s.io/v1/selfsubjectreviews":
                self.rfile.read(int(self.headers.get("Content-Length", "0")))
                info["code"] = 201
                self.reply(201, {"kind": "SelfSubjectReview", "apiVersion": "authentication.k8s.io/v1",
                                 "status": {"userInfo": {"username": f"system:serviceaccount:{project}:inventory"}}})
                return
            if project and self.command == "GET":
                for prefix, kind in [("/apis/apps/v1", "Deployment"), ("/api/v1", "Service")]:
                    if path.path != f"{prefix}/namespaces/{project}/{kind.lower()}s":
                        continue
                    page = parse_qs(path.query)
                    info["code"] = 200
                    paged = project == "alpha" and kind == "Deployment"
                    metadata = {"continue": "cursor+/="} if paged and "continue" not in page else {}
                    if paged and "continue" in page:
                        assert page["continue"] == ["cursor+/="], page
                    names = (["worker"] if metadata else ["api"]) if paged else (
                        ["worker", "api"] if kind == "Deployment" else ["api"]
                    )
                    self.reply(200, {"kind": kind + "List", "apiVersion": prefix.split("/", 2)[2] if kind == "Deployment" else "v1",
                                     "metadata": metadata, "items": [{"metadata": {"name": f"{project}-{name}",
                                        "namespace": "beta" if wrong_resource else project}}
                                         for name in names[:int(page.get("limit", ["20"])[0])]]})
                    return
            self.reply(403, {"kind": "Status", "apiVersion": "v1", "status": "Failure",
                             "reason": "Forbidden", "message": "This fixture grant permits only its own namespace inventory.", "code": 403})

        do_GET = do_POST = do_DELETE = handle_request

        def log_message(self, *args):
            pass

    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/private/tmp", prefix="kci-")))
        certificate, key = root / "cert", root / "key"
        subprocess.run(["/usr/bin/openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                        "-keyout", key, "-out", certificate, "-days", "1", "-subj", "/CN=127.0.0.1",
                        "-addext", "subjectAltName=IP:127.0.0.1"], check=True, capture_output=True)
        server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Api))
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(certificate, key)
        server.socket = context.wrap_socket(server.socket, server_side=True)
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        stack.callback(server.shutdown)
        server_url = f"https://127.0.0.1:{server.server_port}"

        config_paths = {}
        owner_paths = {}
        for project in ["alpha", "beta", "empty"]:
            workspace = root / project
            workspace.mkdir()
            endpoint = root / f"{project}.sock"
            owner_paths[project] = (workspace, endpoint)
            args = [build / "kraken-server", "--workspace", workspace, "--control-socket", endpoint,
                    "--managed-workspace", "--codex", fixtures / "fake_server.py", "--claude", "/usr/bin/false"]
            if project != "empty":
                kubeconfig = root / f"{project}.kube"
                config_paths[project] = kubeconfig
                private_json(kubeconfig, {
                    "apiVersion": "v1", "kind": "Config", "current-context": "fixture",
                    "clusters": [{"name": "fixture", "cluster": {"server": server_url, "certificate-authority": str(certificate)}}],
                    "contexts": [{"name": "fixture", "context": {"cluster": "fixture", "user": project}}],
                    "users": [{"name": project, "user": {"token": f"token-{project}"}}],
                })
                config = root / f"{project}.json"
                private_json(config, {"kubectl": str(kubectl), "kubeconfig": str(kubeconfig),
                                      "context": "fixture", "namespace": project, "service_account": "inventory"})
                args.extend(["--cloud-inventory", config])
            owner = start(stack, args, output / f"{project}.log")
            wait(endpoint.exists, owner, f"{project} workspace owner")

        workspace, _ = owner_paths["alpha"]
        exposed = workspace / "inventory.kube"
        exposed.write_bytes(config_paths["alpha"].read_bytes())
        exposed.chmod(0o600)
        bad_config = root / "bad-config.json"
        config = json.loads((root / "alpha.json").read_text())
        private_json(bad_config, dict(config, kubeconfig=str(exposed)))
        rejected = subprocess.run([build / "kraken-server", "--workspace", workspace,
                                   "--control-socket", root / "rejected.sock", "--managed-workspace",
                                   "--cloud-inventory", bad_config, "--codex", fixtures / "fake_server.py"],
                                  capture_output=True, text=True, timeout=8)
        assert rejected.returncode != 0 and "outside the inspected workspace" in rejected.stderr, rejected
        exposed.unlink()

        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            configure_ssh(root, listener.getsockname()[1])
        trusted = root / "trusted"
        trusted.write_text("\n".join(line for line in trusted.read_text().splitlines()
                                     if "LocalForward " not in line) + "\n")
        daemon = start(stack, ["/usr/sbin/sshd", "-D", "-e", "-f", root / "sshd"], output / "ssh.log")
        wait(lambda: "Server listening" in (output / "ssh.log").read_text(), daemon, "SSH server")

        def forward(project):
            workspace, endpoint = owner_paths[project]
            local = root / f"view-{project}.sock"
            process = start(stack, ["/usr/bin/ssh", "-N", "-T", "-F", trusted,
                                     "-L", f"{local}:{endpoint}", "-o", "BatchMode=yes",
                                     "-o", "StrictHostKeyChecking=yes", "-o", "ExitOnForwardFailure=yes",
                                     "-o", "StreamLocalBindMask=0177", "fixture-ssh"], output / f"ssh-{project}.log")
            wait(local.exists, process, "private SSH forward")
            hello = request(local, "owner_hello", workspace=str(workspace))
            assert hello["type"] == "inspection_owner", hello
            return local, {"workspace": str(workspace), "engine": hello["engine"]}

        alpha, first = forward("alpha")
        beta, second = forward("beta")
        empty, unconfigured = forward("empty")
        for endpoint, fields, project in [(alpha, first, "alpha"), (beta, second, "beta")]:
            response = request(endpoint, "cloud_inventory", **fields)
            assert response == {"type": "cloud_inventory", "result": {"Ok": {
                "context": "fixture", "account": f"system:serviceaccount:{project}:inventory", "project": project,
                "deployments": {"names": [f"{project}-api", f"{project}-worker"], "more_available": False},
                "services": {"names": [f"{project}-api"], "more_available": False},
            }}}, response
        count = len(access)
        assert request(alpha, "cloud_inventory", **dict(first, workspace=second["workspace"])) == {"type": "wrong_workspace"}
        assert request(alpha, "cloud_inventory", **dict(first, engine="stale")) == {"type": "engine_changed"}
        assert request(alpha, "cloud_inventory", **first, namespace="beta") == {"type": "invalid_request"}
        assert request(alpha, "cloud_inventory_write", **first) == {"type": "invalid_request"}
        assert "not configured" in request(empty, "cloud_inventory", **unconfigured)["result"]["Err"]
        assert len(access) == count

        subjects["token-alpha"] = "beta"
        assert "different service account" in request(alpha, "cloud_inventory", **first)["result"]["Err"]
        assert len(access) == count + 1 and access[-1]["path"].endswith("selfsubjectreviews")
        subjects["token-alpha"] = "alpha"
        wrong_resource = True
        assert "outside the configured inventory scope" in request(alpha, "cloud_inventory", **first)["result"]["Err"]
        wrong_resource = False

        def refused(args, data=None):
            process = subprocess.run([kubectl, "--kubeconfig", config_paths["alpha"], *args],
                                     input=data, capture_output=True, text=True, timeout=8)
            assert process.returncode != 0 and "Forbidden" in process.stderr, process

        refused(["get", "--raw", "/api/v1/namespaces/beta/services"])
        refused(["create", "--raw", "/api/v1/namespaces/alpha/services", "-f", "-"], "{}")
        assert [(entry["method"], entry["code"]) for entry in access[-2:]] == [("GET", 403), ("POST", 403)]

        workspace, endpoint = owner_paths["alpha"]
        picture = output / "cloud-inventory.png"
        viewer = subprocess.run([build / "kraken", "--ssh-host", "fixture-ssh", "--ssh-config", trusted,
                                 "--workspace", workspace, "--owner-socket", endpoint, "--snapshot", picture],
                                env=dict(os.environ, CODEX_CLIENT_VISUAL_FIXTURE="1",
                                         CODEX_CLIENT_SNAPSHOT_VIEW="popup-cloud-inventory"),
                                capture_output=True, text=True, timeout=30)
        (output / "viewer.log").write_text(viewer.stdout + viewer.stderr)
        assert viewer.returncode == 0 and picture.is_file(), viewer.stderr
        (output / "api-access.json").write_text(json.dumps(access, indent=2) + "\n")


if __name__ == "__main__":
    build, output = map(lambda path: Path(path).resolve(), sys.argv[1:])
    output.mkdir(parents=True, exist_ok=True)
    verify(build, output)
    print("Verified scoped Kubernetes inventory, SSH provenance, write refusal, and the AppKit preview.")
