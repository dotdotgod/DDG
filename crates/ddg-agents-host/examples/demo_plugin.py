#!/usr/bin/env python3
"""DDG protocol v2 plugin (stdio JSON-RPC 2.0).

Example plugin.toml (approve only with host_read to see writes denied):
name = "demo"
version = "0.1.0"
protocol_version = 2
command = ["python3", "./demo_plugin.py"]
capabilities = ["host_read"]
methods = ["ext.demo.echo", "ext.demo.room_count", "ext.demo.try_forbidden_write", "ext.demo.crash"]
"""

from collections import deque
import json
import sys

next_rev_id = 1000
pending = deque()


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def reverse_call(method, params):
    global next_rev_id
    req_id = next_rev_id
    next_rev_id += 1
    send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    while True:
        raw = sys.stdin.readline()
        if not raw:
            raise EOFError("host closed pipe")
        msg = json.loads(raw)
        if "method" in msg and "id" in msg:
            pending.append(msg)
        elif msg.get("id") == req_id:
            return msg


def requests():
    while True:
        if pending:
            yield pending.popleft()
            continue
        raw = sys.stdin.readline()
        if not raw:
            return
        if raw.strip():
            yield json.loads(raw)


for req in requests():
    req_id = req.get("id")
    method = req.get("method", "")
    params = req.get("params") or {}

    if method == "plugin.hello":
        if params.get("protocol_version") != 2:
            send({"jsonrpc": "2.0", "id": req_id, "error": {
                "code": -32602, "message": "expected DDG plugin protocol 2",
                "data": {"kind": "invalid_params", "code": "unsupported_plugin_protocol"},
            }})
            continue
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "name": "demo",
                "version": "0.1.0",
                "methods": [
                    {"name": "ext.demo.echo", "description": "Echo back input payload"},
                    {"name": "ext.demo.room_count", "description": "Read room count via host_read"},
                    {"name": "ext.demo.try_forbidden_write", "description": "Attempt forbidden host_write"},
                    {"name": "ext.demo.crash", "description": "Simulate plugin process crash"},
                ],
                "events": [],
            },
        })
    elif method == "ext.demo.echo":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"echo": params.get("text", "")}})
    elif method == "ext.demo.room_count":
        reply = reverse_call("host.catalog_get", {})
        if "error" in reply and reply["error"] is not None:
            send({"jsonrpc": "2.0", "id": req_id, "error": reply["error"]})
        else:
            rooms = reply["result"].get("rooms", [])
            room_ids = [room["id"] for room in rooms]
            send({"jsonrpc": "2.0", "id": req_id, "result": {
                "rooms": len(room_ids), "room_ids": room_ids,
            }})
    elif method == "ext.demo.try_forbidden_write":
        reply = reverse_call("host.room_create", {"cols": 80, "rows": 24})
        if "error" in reply and reply["error"] is not None:
            send({"jsonrpc": "2.0", "id": req_id, "error": reply["error"]})
        else:
            send({"jsonrpc": "2.0", "id": req_id, "result": {"unexpected": True}})
    elif method == "ext.demo.crash":
        sys.exit(1)
    elif req_id is not None:
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32001,
                "message": f"unknown method {method}",
                "data": {"kind": "not_found"},
            },
        })
