#!/usr/bin/env python3
"""Tests for the push path (tray agent on a desktop -> POST /api/ingest).

The dashboard, the history and the MCP tools only know one shape: the agent
snapshot. A push therefore has to be normalised into exactly that shape, and it
has to disappear from "online" when the client stops pushing.

Run:  python3 test_push_units.py
"""
from __future__ import annotations

import os
import sys
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "app"))

import web  # noqa: E402

CHECKS = {"ok": 0, "fail": 0}


def check(name, cond, detail=""):
    if cond:
        CHECKS["ok"] += 1
        print(f"  ok   {name}")
    else:
        CHECKS["fail"] += 1
        print(f"  FAIL {name} {detail}")


def test_snapshot():
    print("push_snapshot()")
    payload = {
        "hostname": "mint-labor",
        "client": "netspy-tray 0.1.0",
        "version": "tray 0.1.0",
        "ts": 111,  # falsche Client-Zeit darf nicht durchkommen
        "totals": {"rx": 1234.5, "tx": "77"},
        "interfaces": [{"name": "enp5s0", "rx": 1234.5, "tx": 77}],
        "system": {"cpu": 12.5, "mem_total": 32000000000, "mem_used": 8000000000},
        "storage": [{"key": "/", "total": 100, "free": 40}],
        "permissions": [{"id": "proc", "ok": True}],
    }
    snap = web.push_snapshot(payload)
    check("hostname uebernommen", snap["hostname"] == "mint-labor")
    check("als push markiert", snap.get("push") is True)
    check("ts = Serverzeit", snap["ts"] > 111 and abs(snap["ts"] - time.time()) < 5)
    check("Totals numerisch", snap["totals"] == {"rx": 1234.5, "tx": 77.0}, snap["totals"])
    check("Interfaces erhalten", len(snap["interfaces"]) == 1)
    check("System-Keys da", set(snap["system"]) == {"cpu", "cpu10", "mem_total", "mem_used", "procs"},
          snap["system"].keys())
    check("mem_total int", isinstance(snap["system"]["mem_total"], int))
    check("Rechte-Liste durchgereicht", snap["permissions"][0]["id"] == "proc")

    # Was ein Client nicht liest, fehlt -> das Dashboard braucht trotzdem alle Keys
    empty = web.push_snapshot({"hostname": "x"})
    for key in ("totals", "rest", "interfaces", "processes", "containers", "disk",
                "storage", "system", "docker", "ss_error", "ss_ok", "pid1", "proc_count"):
        check(f"Default fuer {key}", key in empty)
    check("leere Listen statt None", empty["processes"] == [] and empty["containers"] == [])
    check("kaputte Listen verworfen", web.push_snapshot({"hostname": "x", "interfaces": "nein"})["interfaces"] == [])
    check("kaputte Zahlen werden 0", web.push_snapshot({"hostname": "x", "totals": {"rx": "abc"}})["totals"]["rx"] == 0.0)


def test_monitor_push():
    print("Monitor mit push-Server")
    mon = web.Monitor(servers=[{"name": "Mint", "url": "push"}], token="tok",
                      config_dir="/tmp/netspy-push-test", env_servers=[])
    name, snap, err, ms = mon._poll_one({"name": "Mint", "url": "push"})
    check("vor dem ersten Schub Fehler", bool(err) and "first push" in err, err)

    payload = {"hostname": "Mint", "totals": {"rx": 10, "tx": 20},
               "interfaces": [{"name": "enp5s0", "rx": 10, "tx": 20}]}
    mon.pushed["Mint"] = (time.monotonic(), web.push_snapshot(payload))
    name, snap, err, ms = mon._poll_one({"name": "Mint", "url": "push"})
    check("nach dem Schub online", err is None and name == "Mint")
    check("Snapshot ist der Schub", snap["totals"]["rx"] == 10.0)

    mon.pushed["Mint"] = (time.monotonic() - web.PUSH_TTL - 1, snap)
    name, snap2, err, ms = mon._poll_one({"name": "Mint", "url": "push"})
    check("nach PUSH_TTL offline", bool(err) and "no push for" in err, err)

    mon.set_servers([{"name": "Anders", "url": "push"}])
    check("entfernter Server wird vergessen", "Mint" not in mon.pushed)


def test_poller_loop_skips_push():
    print("poll_loop pollt Push-Hosts nicht per HTTP")
    mon = web.Monitor(servers=[{"name": "Mint", "url": "push"}], token="tok",
                      config_dir="/tmp/netspy-push-test", env_servers=[])
    calls = []
    real = web._fetch_snapshot if hasattr(web, "_fetch_snapshot") else None
    if real is not None:
        web._fetch_snapshot = lambda url, token, cfg: calls.append(url) or ({}, 0.0)
    try:
        mon._poll_one({"name": "Mint", "url": "push"})
    finally:
        if real is not None:
            web._fetch_snapshot = real
    check("kein HTTP-Aufruf fuer push", calls == [], str(calls))


def main():
    test_snapshot()
    test_monitor_push()
    test_poller_loop_skips_push()
    print(f"\n{CHECKS['ok']} ok, {CHECKS['fail']} failed")
    return 1 if CHECKS["fail"] else 0


if __name__ == "__main__":
    sys.exit(main())
