#!/usr/bin/env python3
"""Supply two loaded chats and a matching Stop receipt after its RPC reply."""
import json
from pathlib import Path
import sys
import time

TARGET = "5aed172c-e604-4cdf-a287-dd4018ec4ea8"
OTHER = "dc10fddb-94c5-432b-84b3-f225264bcb40"
active = {}


def emit(frame):
    print(json.dumps(frame), flush=True)


for line in sys.stdin:
    packet = json.loads(line)
    if "id" not in packet:
        continue
    method = packet["method"]
    ident = packet["id"]
    params = packet.get("params") or {}
    thread = params.get("threadId")
    result = {}
    stopped = None
    if method == "account/read":
        result = {"account": {"type": "chatgpt"}}
    elif method in ("thread/resume", "thread/read"):
        result = {"thread": {"id": thread, "ephemeral": False, "cwd": str(Path.cwd()),
                             "status": {"type": "active" if thread in active else "idle"}}}
    elif method == "thread/loaded/list":
        result = {"data": [TARGET, OTHER], "nextCursor": None}
    elif method == "thread/queue/list" and thread == OTHER and Path("queued").exists():
        result = {"data": [{"id": "unrelated-queued", "input": [{"type": "text", "text": "Leave this queued"}]}],
                  "nextCursor": None}
    elif method in ("thread/turns/list", "thread/queue/list", "model/list"):
        result = {"data": [], "nextCursor": None}
    elif method == "thread/goal/get":
        result = {"goal": None}
    elif method == "turn/start":
        turn = "turn-" + thread
        active[thread] = turn
        result = {"turn": {"id": turn, "status": "inProgress"}}
    elif method == "turn/interrupt":
        stopped = active.pop(thread)
        assert params["turnId"] == stopped
        with Path("stopped.log").open("a") as log:
            print(thread, file=log)
    emit({"id": ident, "result": result})
    if stopped:
        time.sleep(.1)
        emit({"method": "turn/completed", "params": {
            "threadId": thread, "turn": {"id": stopped, "status": "interrupted"},
        }})
