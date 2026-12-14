#!/usr/bin/env python3
"""Persist only enough state to model a saved turn across a fixture worker exit."""

import json
import os
from pathlib import Path
import sys
import time

root = Path.cwd()
case = (root / "recovery-case").read_text()
workers = root / "workers.jsonl"
replacement = workers.exists()
with workers.open("a") as output:
    print(json.dumps([os.getpid(), time.monotonic()]), file=output)
if replacement and case == "exhausted":
    sys.exit(3)

turn = {"id": "initial-turn", "status": "inProgress"}
thread = {"id": os.getenv("KRAKEN_FIXTURE_THREAD_ID", "fixture-thread"), "cwd": str(root), "ephemeral": False, "status": {"type": "idle"}}
if title := os.getenv("KRAKEN_FIXTURE_THREAD_TITLE"):
    thread["name"] = title
if case == "confirmed-release":
    thread["modelProvider"] = "openai"
    thread["path"] = str(Path(os.environ["CODEX_HOME"]) / "sessions" / f"rollout-fixture-{thread['id']}.jsonl")
    unrelated = str((root / "unrelated-thread").read_text()) if (root / "unrelated-thread").exists() else None

def emit(packet):
    print(json.dumps(packet), flush=True)


def log(name):
    with (root / "requests.log").open("a") as output:
        print(name, file=output)


def moved_history():
    sessions = Path(os.environ["CODEX_HOME"]) / "sessions"
    path = next(sessions.rglob(f"rollout-*-{thread['id']}.jsonl"), None)
    if path is None:
        return []
    saved = path.read_text()
    reply = "Reply saved on the linked owner."
    if os.getenv("KRAKEN_FIXTURE_FIND_IMPORTED") == "1" and reply not in saved:
        row = json.dumps({"type": "response_item", "payload": {"type": "message", "role": "assistant",
                         "content": [{"type": "output_text", "text": reply}]}})
        with path.open("a") as output:
            print(row, file=output)
        saved += row
    items = [{"type": "userMessage", "content": [{"type": "text", "text": "Disposable move history."}]}]
    if "A later reply from the Mac." in saved:
        items.append({"type": "agentMessage", "text": "A later reply from the Mac."})
    if reply in saved:
        items.append({"type": "agentMessage", "text": reply})
    return [{"id": "move-fixture-turn", "status": "completed", "items": items}]


for frame in sys.stdin:
    packet = json.loads(frame)
    method = packet.get("method")
    if "id" not in packet:
        continue
    if method is None:  # The initial approval has no reply while the worker is disconnected.
        log("approval-reply")
        continue
    params = packet.get("params") or {}
    identifier = packet["id"]
    if case == "confirmed-release":
        log(f"wire {method}")
    result = {}
    if method == "account/read":
        result = {"account": {"type": "chatgpt"}}
    elif method == "config/read" and case == "confirmed-release":
        result = {"config": {"model_provider": "openai"}}
    elif method == "accountSession/list":
        account = "other-workspace" if replacement and case == "account-changed" else "test-workspace"
        result = {"activeSessionId": "session", "sessions": [{
            "sessionId": "session", "isActive": True, "userId": "user", "selectedWorkspaceAccountId": account,
        }]}
    elif method in ("thread/start", "thread/read", "thread/resume"):
        if method == "thread/resume" and case == "fenced-release":
            log("resume")
        result = {"thread": thread}
        if method == "thread/resume" and case == "confirmed-release":
            result["modelProvider"] = thread["modelProvider"]
        if method == "thread/read" and case == "confirmed-release":
            if os.getenv("KRAKEN_FIXTURE_FIND_IMPORTED") == "1":
                sessions = Path(os.environ["CODEX_HOME"]) / "sessions"
                path = next(sessions.rglob(f"rollout-*-{thread['id']}.jsonl"), None)
                if path is None:
                    emit({"id": identifier, "error": {"code": -32602, "message": "Thread not found"}})
                    continue
                result = {"thread": dict(thread, path=str(path))}
            if params.get("threadId") == unrelated and (root / "unrelated-active").is_file():
                result = {"thread": dict(thread, id=unrelated, status={"type": "active"})}
            elif (root / "selected-active").is_file():
                result = {"thread": dict(thread, status={"type": "active"})}
        if replacement and method == "thread/read" and case == "wrong-thread-workspace":
            result = {"thread": dict(thread, cwd=str(root.parent))}
        if "initialTurnsPage" in params:
            log("attach-recovery")
            assert replacement and case in ("active", "active-stopped", "completion-race", "notice-conflict", "workspace-mismatch")
            if case in ("completion-race", "notice-conflict", "workspace-mismatch"):
                emit({"method": "turn/completed", "params": {"threadId": thread["id"], "turn": dict(turn, status="completed")}})
            if case == "notice-conflict":
                emit({"method": "turn/completed", "params": {"threadId": thread["id"], "turn": dict(turn, status="failed")}})
            result = {"thread": dict(thread, status={"type": "active"}), "initialTurnsPage": {"data": [turn]}}
            if case == "workspace-mismatch":
                result["thread"]["cwd"] = str(root.parent)
    elif method == "turn/start":
        log("submit")
        assert not replacement, "a replacement worker must not submit a new turn"
        assert params["threadId"] == thread["id"]
        if os.getenv("KRAKEN_FIXTURE_CAPTURE_ATTACHMENT") == "1":
            (root / "attachment-turn.json").write_text(json.dumps(params["input"]))
        result = {"turn": turn}
    elif method == "turn/interrupt":
        log("stop")
        assert case == "active-stopped" or case == "stopped" and not replacement
        if replacement:
            emit({"method": "turn/completed", "params": {"threadId": thread["id"], "turn": dict(turn, status="interrupted")}})
    elif method == "thread/turns/list":
        if params.get("limit") == 8:
            log("read-recovery")
            assert replacement and case not in ("account-changed", "wrong-thread-workspace", "previously-completed", "previously-interrupted", "malformed")
            assert params["threadId"] == thread["id"]
            status = {"active": "inProgress", "active-stopped": "inProgress", "completion-race": "inProgress", "notice-conflict": "inProgress",
                      "workspace-mismatch": "inProgress", "completed": "completed", "failed": "failed"}.get(case, "interrupted")
            data = [dict(turn, status=status)]
            if case == "missing":
                data = [dict(turn, id="other-turn", status="completed")]
            elif case == "conflict":
                data.append(dict(turn, status="completed"))
            result = {"data": data}
        elif case == "confirmed-release" and os.getenv("KRAKEN_FIXTURE_MOVE_HISTORY") == "1":
            result = {"data": moved_history()}
        else:
            result = {"data": []}
    elif method in ("thread/list", "model/list", "thread/queue/list"):
        result = {"data": [], "nextCursor": None}
        if method == "thread/list" and case == "confirmed-release" and os.getenv("KRAKEN_FIXTURE_CATALOG") == "1":
            sessions = Path(os.environ["CODEX_HOME"]) / "sessions"
            if next(sessions.rglob(f"rollout-*-{thread['id']}.jsonl"), None):
                result["data"] = [thread]
        if method == "thread/queue/list" and case == "confirmed-release" and (root / "selected-queued").is_file():
            result["data"] = [{"id": "pending"}]
    elif method == "thread/loaded/list" and case == "confirmed-release":
        log("loaded-for-release")
        result = {"data": [thread["id"]], "nextCursor": None}
        if unrelated and (root / "unrelated-active").is_file():
            result["data"].insert(0, unrelated)
    elif method == "thread/goal/get" and case == "confirmed-release":
        result = {"goal": None}
    elif method == "initialize":
        result = {"userAgent": "fixture"}
    emit({"id": identifier, "result": result})
    if method == "turn/start":
        if case in ("previously-completed", "previously-interrupted", "confirmed-release"):
            status = "completed" if case == "confirmed-release" else case.removeprefix("previously-")
            emit({"method": "turn/completed", "params": {"threadId": thread["id"], "turn": dict(turn, status=status)}})
        else:
            emit({"id": 901, "method": "item/commandExecution/requestApproval", "params": {
                "threadId": thread["id"], "turnId": turn["id"], "itemId": "pending-approval",
                "command": "pwd", "cwd": str(root),
            }})
