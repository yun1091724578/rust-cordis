#!/usr/bin/env python3
"""Minimal zero-dependency Python 3 stdio worker speaking `cordis-process/1`."""

import json
import os
import sys


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def main():
    send(
        {
            "type": "hello",
            "proto": "cordis-process/1",
            "worker_version": "0.1.0-py",
            "pid": os.getpid(),
            "capabilities": ["echo", "add"],
        }
    )
    config = None
    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        frame = json.loads(raw)
        kind = frame.get("type")
        if kind == "ping":
            send({"type": "pong", "seq": frame.get("seq", 0)})
        elif kind == "configure":
            config = frame.get("config")
            send({"type": "res", "id": frame["id"], "ok": True})
        elif kind == "shutdown":
            break
        elif kind == "req":
            req_id = frame["id"]
            method = frame.get("method")
            args = frame.get("args") or {}
            if method == "echo":
                send(
                    {
                        "type": "res",
                        "id": req_id,
                        "ok": {
                            "args": args,
                            "correlation_id": frame.get("correlation_id"),
                            "caller": frame.get("caller"),
                            "config": config,
                            "pid": os.getpid(),
                        },
                    }
                )
            elif method == "add":
                a = int(args.get("a", 0))
                b = int(args.get("b", 0))
                send({"type": "res", "id": req_id, "ok": {"sum": a + b}})
            else:
                send(
                    {
                        "type": "res",
                        "id": req_id,
                        "err": {
                            "code": "worker.unknown_method",
                            "category": "business",
                            "certainty": "not_executed",
                            "retry": "never",
                            "message": f"unknown method `{method}`",
                        },
                    }
                )


if __name__ == "__main__":
    main()
