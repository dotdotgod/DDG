#!/usr/bin/env python3
"""Opt-in v2 example; stdout is reserved for newline-delimited JSON-RPC."""

import json
import sys

METHOD = "ext.visible_demo.state"


def send(**fields):
    print(json.dumps(dict(jsonrpc="2.0", **fields)), flush=True)


class Watch:
    def __init__(self):
        self.generation = None
        self.next_id = 0
        self.pending = None
        self.queue = []
        self.refresh_floor = -1
        self.watermark = self.last = -1
        self.rooms = []
        self.tabs = {}
        self.activities = {}

    def refresh(self, seq):
        self.refresh_floor = max(self.refresh_floor, seq)
        if self.pending is None:
            self.next_id += 1
            self.pending = f"snapshot-{self.next_id}"
            send(id=self.pending, method="host.visible_state_get", params={})

    def snapshot(self, result):
        self.pending = None
        if result is None:
            # A failed read is not disclosed as a fresh snapshot; wait for the next event.
            return
        if result["instance_gen"] != self.generation or result["event_seq"] < self.last:
            self.refresh(self.last)
            return
        self.watermark = self.last = result["event_seq"]
        self.rooms = result["catalog"]["rooms"]
        self.tabs = {
            tab["id"]: (room["id"], tab["run_generation"])
            for room in self.rooms for tab in room["tabs"]
        }
        self.activities = {a["tab_id"]: a for a in result["activities"]}
        if self.refresh_floor > self.watermark:
            self.refresh(self.refresh_floor)
            return
        self.refresh_floor = -1
        queued, self.queue = self.queue, []
        for event in queued:
            self.event(event)

    def event(self, event):
        if self.generation is None or event["instance_gen"] != self.generation:
            return
        seq = event["event_seq"]
        kind = event["type"]
        if kind == "state_resync_required":  # initial or overflow
            self.refresh(seq)
        elif seq <= self.watermark:
            return  # covered by the snapshot
        elif self.pending is not None:
            if len(self.queue) == 64:
                self.refresh(max(seq, *(item["event_seq"] for item in self.queue)))
                self.queue.clear()
            else:
                self.queue.append(event)
        elif self.refresh_floor >= 0:
            self.refresh(seq)  # retry a failed snapshot; never apply deltas to stale state
        elif seq <= self.last:
            self.refresh(self.last)  # delayed/reversed; never apply it
        elif self.watermark < 0 or kind in ("room_changed", "tab_changed"):
            # Structural notifications identify the change, but don't carry full records.
            self.refresh(seq)
        elif kind == "agent_status_changed":
            tab = event["tab_id"]
            identity = self.tabs.get(tab)
            gen = event["run_generation"]
            if identity and gen < identity[1]:
                return  # old tab run, even if this event has a larger global seq
            if identity != (event["room_id"], gen):
                self.refresh(seq)
                return
            previous = self.activities.get(tab)
            if previous and (gen, event["activity_seq"]) <= (
                previous["run_generation"], previous["activity_seq"]
            ):
                self.refresh(seq)
                return
            self.activities[tab] = {
                key: event[key] for key in (
                    "tab_id", "room_id", "run_generation", "state", "activity_seq", "seen_seq"
                )
            }
            self.last = seq

    def receive(self, message):
        method = message.get("method")
        request = message.get("id")
        if method == "plugin.hello":
            params = message["params"]
            self.generation = params["instance_gen"]
            send(id=request, result={
                "name": "visible_demo", "version": "0.1.0",
                "methods": [{"name": METHOD, "description": "Summarize observed visible state"}],
                "events": params["subscribed_topics"],
            })
        elif method == "plugin.event":
            self.event(message["params"])
        elif method == METHOD:
            send(id=request, result={
                "ready": self.watermark >= 0 and self.pending is None and self.refresh_floor < 0,
                "event_seq": self.last,
                "room_count": len(self.rooms),
                "activities": list(self.activities.values()),
            })
        elif method is None and self.pending is not None and request == self.pending:
            self.snapshot(message.get("result"))


if __name__ == "__main__":
    watch = Watch()
    for raw in sys.stdin:
        watch.receive(json.loads(raw))
