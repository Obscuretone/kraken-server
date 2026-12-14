#!/usr/bin/env python3
"""Model an App Server that can read a saved chat held by another writer."""
import json
from pathlib import Path
import sys

workspace = Path.cwd()
thread = {"id": "writer-chat", "name": "Saved writer chat", "cwd": str(workspace),
          "ephemeral": False, "status": {"type": "idle"}}


def emit(frame):
    print(json.dumps(frame), flush=True)


for line in sys.stdin:
    packet = json.loads(line)
    if "id" not in packet:
        continue
    identifier = packet["id"]
    method = packet.get("method")
    params = packet.get("params") or {}
    result = {}
    if method == "initialize":
        result = {"userAgent": "writer-fixture"}
    elif method == "account/read":
        result = {"account": {"type": "chatgpt"}}
    elif method == "thread/list":
        result = {"data": [thread], "nextCursor": None}
    elif method == "thread/resume":
        assert params["threadId"] == thread["id"]
        if not (workspace / "allow-write").exists():
            emit({"id": identifier, "error": {"code": -32600,
                  "message": "thread writer-chat already has an active writer"}})
            continue
        result = {"thread": thread}
    elif method == "thread/read":
        assert params["threadId"] == thread["id"]
        result = {"thread": dict(thread, cwd=str(workspace.parent))
                  if (workspace / "wrong-workspace").exists() else thread}
    elif method == "thread/turns/list":
        assert params["threadId"] == thread["id"] and not (workspace / "wrong-workspace").exists()
        older = params.get("cursor") == "older"
        result = {"data": [{"id": "older-turn" if older else "latest-turn", "status": "completed",
                            "items": [{"id": "saved-response", "type": "agentMessage",
                                       "text": "Older writer history" if older else "Latest writer history"}]}],
                  "nextCursor": None if older else "older"}
    elif method in ("model/list", "thread/queue/list"):
        result = {"data": [], "nextCursor": None}
    elif method == "turn/start":
        assert (workspace / "allow-write").exists() and params["threadId"] == thread["id"]
        text = params["input"][0]["text"]
        assert "Explicit message after writer release" in text, text
        with (workspace / "sent").open("a") as sent:
            print("sent", file=sent)
        turn = {"id": "new-turn", "status": "completed"}
        emit({"id": identifier, "result": {"turn": turn}})
        emit({"method": "turn/completed", "params": {"threadId": thread["id"], "turn": turn}})
        continue
    elif method in ("thread/start", "thread/archive", "turn/interrupt"):
        raise AssertionError(f"unexpected write {method}")
    emit({"id": identifier, "result": result})
