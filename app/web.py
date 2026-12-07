#!/usr/bin/env python3
"""NetSpy-Web: dashboard server (polling, ring buffer, static frontend).

ROLE=web: serves the web UI (:8090), polls local/remote agents and
optionally exposes an agent API (:8091) when a local sampler is active
(SERVERS contains "X=local").

Configuration (env):
  SERVERS     "Unraid=local;TrueNAS=http://10.10.10.20:8091"  (example IPs)
  UPLINK      "br0"                (comma-separated, empty = auto)
  DOCKER_SOCK "/var/run/docker.sock"  (empty = disabled)
  AGENT_TOKEN ""                   (optional, shared token)
  MCP_TOKEN   ""                   (optional; MCP listener starts only when set)
  MCP_PORT    "8092"               (read-only MCP endpoint, POST /mcp)
  CONFIG_DIR  "/data"              (writable volume; servers.json lives here)

Server list: if <CONFIG_DIR>/servers.json exists (and is valid) it wins.
Otherwise the SERVERS env var is used (fallback — old composes keep
working without a volume). The settings UI writes servers.json and
shows a hint when the directory is not writable.
"""
from __future__ import annotations

import hmac
import json
import os
import re
import shutil
import subprocess
import threading
import time
import urllib.request
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from agent import Sampler, start_agent
from mcp_server import McpController
from settings_store import load_settings, resolve_mcp, settings_path, update_settings
from shared import load_version, local_ipv4

STATIC_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "static")
MIME = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".svg": "image/svg+xml",
    ".png": "image/png",
}


VERSION = load_version()


def parse_servers(spec: str) -> list:
    """'Unraid=local;TrueNAS=http://host:8091' -> [{'name','url'|None}, ...]"""
    out = []
    for part in spec.split(";"):
        part = part.strip()
        if not part:
            continue
        if "=" in part:
            name, url = part.split("=", 1)
            name, url = name.strip(), url.strip()
        else:
            name, url = part, "local"
        out.append({"name": name or url, "url": None if url == "local" else url})
    return out


def config_path(config_dir: str) -> str:
    return os.path.join(config_dir, "servers.yaml")


def config_legacy_path(config_dir: str) -> str:
    return os.path.join(config_dir, "servers.json")


def config_writable(config_dir: str) -> bool:
    """Nur True, wenn <config_dir> ein GEMOUNTETES Volume ist UND wirklich
    beschrieben werden kann (Schreib-Test + Dateisystem-Vergleich).

    Ein Verzeichnis, das der Container selbst im Image-Layer anlegt, wuerde
    ein Container-Recreate/Update nicht ueberleben — Speichern dorthin waere
    nutzlos. Erkennung: gemountete Verzeichnisse liegen auf einem anderen
    Dateisystem (st_dev) als der Container-Root. Zusaetzlich wird ein echter
    Schreib-Test gemacht (faengt z. B. fehlende Rechte bei cap_drop: [ALL]
    ohne CAP_DAC_OVERRIDE auf fremden 755-Verzeichnissen)."""
    try:
        os.makedirs(config_dir, exist_ok=True, mode=0o777)
        if not os.access(config_dir, os.W_OK):
            return False
        root_dev = os.stat("/").st_dev
        if os.stat(config_dir).st_dev == root_dev:
            return False
        # Echter Schreib-Test (Datei anlegen + loeschen)
        probe = os.path.join(config_dir, ".write_test")
        with open(probe, "w") as f:
            f.write("ok")
        os.remove(probe)
        return True
    except OSError:
        return False


def _valid_servers(data) -> list | None:
    """Normalisiert eine Server-Liste (dict-Liste) oder None wenn ungueltig.

    'local' wird zu url=None normalisiert (lokaler Sampler)."""
    if not (isinstance(data, list) and data):
        return None
    out = []
    for s in data:
        if not (isinstance(s, dict) and s.get("name")):
            return None
        url = s.get("url")
        if url is not None and str(url).strip().lower() == "local":
            url = None
        out.append({"name": str(s["name"]), "url": url})
    return out


def _read_file(path: str):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return None


def _config_servers_list(config_dir: str) -> list:
    """Valide Server aus der Config-Datei (yaml -> json Legacy) oder [].
    Ohne Env-Fallback — die Env-Server werden separat gehalten."""
    txt = _read_file(config_path(config_dir))
    if txt is not None:
        try:
            import yaml
            v = _valid_servers(yaml.safe_load(txt))
            if v:
                return v
        except Exception:
            pass
    txt = _read_file(config_legacy_path(config_dir))
    if txt is not None:
        try:
            v = _valid_servers(json.loads(txt))
            if v:
                return v
        except Exception:
            pass
    return []


def merge_servers(env_servers: list, config_servers: list) -> list:
    """Env-Server (Basis) + Config-Server (ergaenzen/ueberschreiben).

    Bei Namensgleichheit gewinnt der Config-Eintrag. Ist beides leer,
    wird ein lokaler Server ('Main=local') ergaenzt, damit das Dashboard
    immer starten kann."""
    merged: list = []
    names: set = set()
    for s in list(config_servers) + list(env_servers):
        if s["name"] in names:
            continue
        names.add(s["name"])
        merged.append(s)
    if not merged:
        merged = [{"name": "Main", "url": None}]
    return merged


def load_servers(env_servers: str, config_dir: str) -> list:
    """Kombinierte Server-Liste: Config-Datei gewinnt, Env ergaenzt.
    Ohne jede Angabe wird ein lokaler Server ('Main=local') ergaenzt."""
    return merge_servers(parse_servers(env_servers), _config_servers_list(config_dir))


def save_servers(servers: list, config_dir: str) -> str:
    """Speichert die Server-Liste atomar als menscheneditierbares
    servers.yaml. Wirft OSError, wenn der Pfad nicht schreibbar ist."""
    os.makedirs(config_dir, exist_ok=True, mode=0o777)
    path = config_path(config_dir)
    tmp = path + ".tmp"
    header = (
        "# NetSpy - Server configuration (written by the Settings tab, "
        "also human-editable)\n"
        "# url: 'local' = sample this host directly, "
        "or http://host:8091 = agent API of another host\n"
    )
    dumpable = [{"name": s["name"], "url": s.get("url") or "local"}
                for s in servers]
    try:
        import yaml
        body = yaml.safe_dump(dumpable, allow_unicode=True, sort_keys=False)
    except ImportError:
        body = json.dumps(dumpable, indent=2)
    with open(tmp, "w") as f:
        f.write(header + body)
    # Auch auf dem Host editierbar machen (Unraid: uid 99/users)
    os.chmod(tmp, 0o666)
    os.replace(tmp, path)
    return path


# Push-Hosts (Tray-Agent auf einem Desktop) melden sich selbst; ist der letzte
# Schub aelter, gilt der Host als offline. 5 s = vier verpasste Intervalle.
PUSH_TTL = 5.0
PUSH_URL = "push"


def push_snapshot(payload: dict) -> dict:
    """Normalise a client push into the shape an agent snapshot has.

    Dashboard, history and the MCP tools all read the same keys, so a push has
    to look like an agent answer. Missing parts get the empty defaults of the
    offline snapshot: a client that cannot read a value sends no value and can
    never break the page. `ts` is server time - a client with a wrong clock must
    not be able to bend the history.
    """
    def num(v) -> float:
        try:
            return float(v or 0)
        except (TypeError, ValueError):
            return 0.0

    def lst(v) -> list:
        return [x for x in v if isinstance(x, dict)] if isinstance(v, list) else []

    def dct(v) -> dict:
        return v if isinstance(v, dict) else {}

    system, totals = dct(payload.get("system")), dct(payload.get("totals"))
    rest, docker = dct(payload.get("rest")), dct(payload.get("docker"))
    return {
        "version": str(payload.get("version") or ""),
        "client": str(payload.get("client") or "netspy-tray"),
        "hostname": str(payload.get("hostname") or ""),
        "ts": time.time(),
        "push": True,
        "totals": {"rx": num(totals.get("rx")), "tx": num(totals.get("tx"))},
        "rest": {"rx": num(rest.get("rx")), "tx": num(rest.get("tx"))},
        "interfaces": lst(payload.get("interfaces")),
        "processes": lst(payload.get("processes")),
        "containers": lst(payload.get("containers")),
        "disk": lst(payload.get("disk")),
        "storage": lst(payload.get("storage")),
        "storage_host": bool(payload.get("storage_host")),
        "system": {
            "cpu": num(system.get("cpu")),
            "cpu10": num(system.get("cpu10")),
            "mem_total": int(num(system.get("mem_total"))),
            "mem_used": int(num(system.get("mem_used"))),
            "procs": lst(system.get("procs")),
        },
        "ss_error": str(payload.get("ss_error") or ""),
        "ss_ok": bool(payload.get("ss_ok")),
        "pid1": str(payload.get("pid1") or ""),
        "proc_count": int(num(payload.get("proc_count"))),
        "docker": {
            "socket": bool(docker.get("socket")),
            "containers": int(num(docker.get("containers"))),
            "macs": 0,
            "fdb": 0,
            "veths_mapped": int(num(docker.get("veths_mapped"))),
        },
        # Was der Client lesen durfte (Rechte-Check) - landet im Dashboard-Status
        "permissions": lst(payload.get("permissions")),
    }


class Monitor:
    """Pollt alle Server (1/s), haelt History + letzte Snapshots."""

    def __init__(self, servers: list, uplink: str = "", docker_sock: str = "",
                 token: str = "", config_dir: str = "/data",
                 env_servers: list | None = None,
                 config_servers: list | None = None):
        self.servers = servers
        self.token = token
        self.config_dir = config_dir
        # Herkunft getrennt halten: Env-Server (Basis) + Config-Datei-Server
        self.env_servers: list = env_servers if env_servers is not None else list(servers)
        self.config_servers: list = config_servers if config_servers is not None else []
        self.storage_store: StorageStore | None = None
        self._last_storage_tick: float = 0.0
        self._uplink = uplink
        self._docker_sock = docker_sock
        self.lock = threading.Lock()
        self.history: dict = {}
        self.proc_history: dict = {}   # server -> {proc_name -> deque[(ts,rx,tx)]}
        self.proc_snaps: dict = {}     # server -> deque[(ts, [[name,cont,rx,tx],...])]
        self.latency: dict = {}        # server -> deque[(ts, ms)] (Poll-Antwortzeit)
        self.mem_history: dict = {}    # server -> deque[(ts, mem_used, mem_total)]
        self.cpu_history: dict = {}    # server -> deque[(ts, cpu, cpu10)]
        self.snaps: dict = {}
        # Push-Hosts: name -> (monotonic, snapshot) — zuletzt angenommenes Paket
        self.pushed: dict = {}
        self.online: dict = {}
        self.errors: dict = {}
        self.sampler: Sampler | None = None
        # Wird in main() gesetzt: startet/stoppt den MCP-Listener (Settings-Toggle)
        self.mcp: "McpController | None" = None

        for s in servers:
            name = s["name"]
            self.history[name] = deque(maxlen=3600)  # 1 h bei 1 s
            self.proc_history[name] = {}
            self.proc_snaps[name] = deque(maxlen=300)  # Zeit-Snapshots fuer Hover-Tooltip
            self.latency[name] = deque(maxlen=300)
            self.mem_history[name] = deque(maxlen=300)
            self.cpu_history[name] = deque(maxlen=300)
            self.snaps[name] = None
            self.online[name] = False
            self.errors[name] = ""
            if s["url"] is None:
                self.sampler = Sampler(uplink=uplink, docker_sock=docker_sock)

    def set_servers(self, servers: list) -> None:
        """Server-Liste zur Laufzeit ersetzen (Settings-UI).

        Neue Server werden initialisiert, entfernte aufgeraeumt — bestehende
        Strukturen (History etc.) bleiben erhalten. Falsche/offline Server
        fuehren nur zu leeren Feldern, nie zu einem Crash."""
        with self.lock:
            old = {s["name"] for s in self.servers}
            new = {s["name"] for s in servers}
            for s in servers:
                name = s["name"]
                if name not in self.history:
                    self.history[name] = deque(maxlen=3600)
                    self.proc_history[name] = {}
                    self.proc_snaps[name] = deque(maxlen=300)
                    self.latency[name] = deque(maxlen=300)
                    self.mem_history[name] = deque(maxlen=300)
                    self.cpu_history[name] = deque(maxlen=300)
                self.snaps.setdefault(name, None)
                self.online.setdefault(name, False)
                self.errors.setdefault(name, "")
            for name in old - new:
                self.history.pop(name, None)
                self.proc_history.pop(name, None)
                self.proc_snaps.pop(name, None)
                self.latency.pop(name, None)
                self.mem_history.pop(name, None)
                self.cpu_history.pop(name, None)
                self.snaps.pop(name, None)
                self.pushed.pop(name, None)
                self.online.pop(name, None)
                self.errors.pop(name, None)
            self.servers = servers
            # Lokaler Sampler nachruesten, wenn ein lokaler Server hinzukam
            has_local = any(s.get("url") is None for s in servers)
            if has_local and self.sampler is None:
                self.sampler = Sampler(uplink=self._uplink,
                                       docker_sock=self._docker_sock)

    def _poll_one(self, s):
        """Fetch one server (used by poll_loop in parallel). Returns
        (name, snap, err, latency_ms)."""
        t0 = time.monotonic()
        try:
            if (s.get("url") or "") == PUSH_URL:
                # Kein Poll: der Tray-Agent schiebt selbst. Ein beendeter
                # Client verschwindet dadurch nach PUSH_TTL aus "online",
                # statt mit alten Werten weiterzulaufen.
                got = self.pushed.get(s["name"])
                if got is None:
                    raise RuntimeError("waiting for the first push from the client")
                age = time.monotonic() - got[0]
                if age > PUSH_TTL:
                    raise RuntimeError(f"no push for {int(age)}s - is the tray agent running?")
                return s["name"], got[1], None, (time.monotonic() - t0) * 1000.0
            if s.get("url") is None:
                snap = self.sampler.snapshot() if self.sampler else None
            else:
                snap = self._fetch(s["url"])
            if snap is None:
                raise RuntimeError("no local sampler")
            return s["name"], snap, None, (time.monotonic() - t0) * 1000.0
        except Exception as e:
            return s["name"], None, str(e), None

    def poll_loop(self) -> None:
        """Pollt alle Server PARALLEL — skaliert auf N Hosts,
        ein langsamer Agent blockiert die anderen nicht."""
        workers = max(4, len(self.servers))
        with ThreadPoolExecutor(max_workers=workers) as ex:
            while True:
                for name, snap, err, ms in ex.map(self._poll_one, list(self.servers)):
                    with self.lock:
                        if name not in self.latency:
                            # Server wurde inzwischen ueber die Settings
                            # entfernt (set_servers) — Rennbedingung abfangen
                            continue
                        if snap is not None:
                            self.snaps[name] = snap
                            self.online[name] = True
                            self.errors[name] = ""
                            if ms is not None:
                                self.latency[name].append((time.time(), ms))
                            # RAM-Verlauf (wie latency: Ring-Buffer fuer den Chart)
                            sysd = snap.get("system") or {}
                            if sysd.get("mem_total"):
                                self.mem_history[name].append((
                                    time.time(), sysd.get("mem_used", 0),
                                    sysd["mem_total"],
                                ))
                            # CPU-Verlauf (Host-CPU% live + 10s-Mittel)
                            if sysd.get("cpu") is not None:
                                self.cpu_history[name].append((
                                    time.time(), sysd.get("cpu", 0.0),
                                    sysd.get("cpu10", 0.0),
                                ))
                            self.history[name].append(
                                (snap["ts"], snap["totals"]["rx"], snap["totals"]["tx"])
                            )
                            # Per-Prozess-History (5 min Ring-Buffer pro Prozess)
                            ph = self.proc_history[name]
                            for p in snap.get("processes", []):
                                ph.setdefault(p["name"], deque(maxlen=300)).append(
                                    (snap["ts"], p["rx"], p["tx"])
                                )
                            # Zeit-Snapshots (alle Prozesse zu einem ts) fuer den
                            # eingefrorenen Hover-Tooltip
                            self.proc_snaps[name].append((
                                snap["ts"],
                                [(p.get("name", "?"), p.get("container"),
                                  p.get("rx", 0.0), p.get("tx", 0.0))
                                 for p in snap.get("processes", [])],
                            ))
                        else:
                            self.online[name] = False
                            self.errors[name] = err or ""
                            self.latency[name].append((time.time(), -1.0))
                # Storage-History (60 s)
                if (self.storage_store is not None
                        and time.monotonic() - self._last_storage_tick >= 60):
                    self._last_storage_tick = time.monotonic()
                    with self.lock:
                        snaps_snap = dict(self.snaps)
                    smap = self.storage_store.available_map(self.servers, snaps_snap)
                    self.storage_store.tick(time.time(), smap)
                time.sleep(1.0)

    def _fetch(self, url: str) -> dict:
        # Nur http/https: ein Eintrag in servers.yaml soll den Server nicht
        # dazu bringen, file:// (oder andere Schemata) zu oeffnen.
        u = str(url or "").strip()
        if not u.lower().startswith(("http://", "https://")):
            raise ValueError(f"unsupported server url: {u!r}")
        req = urllib.request.Request(u.rstrip("/") + "/api/metrics")
        if self.token:
            req.add_header("X-Agent-Token", self.token)
        with urllib.request.urlopen(req, timeout=2.5) as r:
            return json.loads(r.read().decode())

    # ------------------------------------------------------------------
    def dashboard(self) -> dict:
        with self.lock:
            series = {}
            for name, h in self.history.items():
                items = list(h)[-300:]  # Frontend uses last 300 points
                series[name] = {
                    "ts": [p[0] for p in items],
                    "rx": [p[1] for p in items],
                    "tx": [p[2] for p in items],
                }

            # Merge process list across all servers (rows = process/container)
            table: dict = {}
            for s in self.servers:
                name = s["name"]
                snap = self.snaps.get(name)
                if not snap:
                    continue
                for p in snap.get("processes", []):
                    row = table.setdefault(p["name"], {"hosts": {}, "kind": "proc"})
                    row["hosts"][name] = {"rx": p["rx"], "tx": p["tx"]}
                    if p.get("container"):
                        row.setdefault("container", p["container"])
                # Container-Zeilen (veth-Summen, z. B. Bridge-Container auf Unraid)
                for c in snap.get("containers", []):
                    row = table.setdefault(c["name"], {"hosts": {}, "kind": "container"})
                    row["hosts"][name] = {"rx": c["rx"], "tx": c["tx"]}
                rest = snap.get("rest") or {"rx": 0.0, "tx": 0.0}
                if rest["rx"] > 0 or rest["tx"] > 0:
                    key = "- not assigned (kernel/UDP) -"
                    row = table.setdefault(key, {"hosts": {}, "kind": "rest"})
                    row["hosts"][name] = {"rx": rest["rx"], "tx": rest["tx"]}

            rows = []
            for pname, v in table.items():
                total = sum(x["rx"] + x["tx"] for x in v["hosts"].values())
                rows.append({"name": pname, "kind": v.get("kind", "proc"),
                             "container": v.get("container"),
                             "total": total, "hosts": v["hosts"]})
            rows.sort(key=lambda r: r["total"], reverse=True)

            # Disk-I/O pro Prozess über alle Server (name x server, read/write)
            dtable: dict = {}
            for s in self.servers:
                name = s["name"]
                snap = self.snaps.get(name)
                if not snap:
                    continue
                for p in snap.get("disk", []):
                    row = dtable.setdefault(p["name"], {"hosts": {}})
                    row["hosts"][name] = {"read": p["read"], "write": p["write"],
                                          "read10": p.get("read10", 0.0),
                                          "write10": p.get("write10", 0.0)}
                    if p.get("container"):
                        row.setdefault("container", p["container"])

            drows = []
            for pname, v in dtable.items():
                total = sum(x["read"] + x["write"] for x in v["hosts"].values())
                drows.append({"name": pname, "container": v.get("container"),
                              "total": total, "hosts": v["hosts"]})
            drows.sort(key=lambda r: r["total"], reverse=True)

            # CPU/RAM pro Prozess (name x server)
            stable: dict = {}
            for s in self.servers:
                name = s["name"]
                snap = self.snaps.get(name)
                if not snap:
                    continue
                sysd = snap.get("system") or {}
                for p in sysd.get("procs", []):
                    row = stable.setdefault(p["name"], {"hosts": {}})
                    row["hosts"][name] = {"cpu": p["cpu"],
                                          "cpu10": p.get("cpu10", 0.0),
                                          "mem": p["mem"]}
                    if p.get("container"):
                        row.setdefault("container", p["container"])
            srows = []
            for pname, v in stable.items():
                total = sum(x["cpu"] for x in v["hosts"].values())
                srows.append({"name": pname, "container": v.get("container"),
                              "total": total, "hosts": v["hosts"]})
            srows.sort(key=lambda r: r["total"], reverse=True)

            host_sys = {
                s["name"]: (self.snaps.get(s["name"]) or {}).get("system", {})
                for s in self.servers
            }

            return {
                "version": VERSION,
                "servers": [
                    {
                        "name": s["name"],
                        "online": self.online.get(s["name"], False),
                        "error": self.errors.get(s["name"], ""),
                        "hostname": (self.snaps.get(s["name"]) or {}).get("hostname", ""),
                        "version": (self.snaps.get(s["name"]) or {}).get("version", ""),
                        "totals": (self.snaps.get(s["name"]) or {}).get("totals",
                                                                       {"rx": 0.0, "tx": 0.0}),
                    }
                    for s in self.servers
                ],
                "series": series,
                "ifaces": {
                    s["name"]: (self.snaps.get(s["name"]) or {}).get("interfaces", [])
                    for s in self.servers
                },
                "table": rows,
                "disk": drows,
                "system": srows,
                "host_sys": host_sys,
                "latency": {
                    s["name"]: {
                        "ts": [p[0] for p in list(self.latency.get(s["name"], []))],
                        "ms": [p[1] for p in list(self.latency.get(s["name"], []))],
                    }
                    for s in self.servers
                },
                "mem": {
                    s["name"]: {
                        "ts": [p[0] for p in list(self.mem_history.get(s["name"], []))],
                        "used": [p[1] for p in list(self.mem_history.get(s["name"], []))],
                        # Fallback MUSS eine Liste MIT einem 3-Tupel sein:
                        # [...] or [None, None, 0] -> [-1] waere die Zahl 0 und
                        # [-1][2] wirft TypeError ('int' object is not
                        # subscriptable) — das liess das GANZE Dashboard
                        # 500en, solange ein Server (noch) keinen RAM-Sample
                        # geliefert hatte (z. B. offline beim Start).
                        "total": (list(self.mem_history.get(s["name"], []))
                                  or [(None, None, 0)])[-1][2],
                    }
                    for s in self.servers
                },
                "cpu": {
                    s["name"]: {
                        "ts": [p[0] for p in list(self.cpu_history.get(s["name"], []))],
                        "cpu": [p[1] for p in list(self.cpu_history.get(s["name"], []))],
                        "cpu10": [p[2] for p in list(self.cpu_history.get(s["name"], []))],
                    }
                    for s in self.servers
                },
                "ts": time.time(),
            }

    def process_history(self, server: str, proc: str) -> dict:
        """History eines Prozesses: {ts, rx, tx} (letzte 300 Punkte)."""
        with self.lock:
            ph = self.proc_history.get(server, {}).get(proc)
            if not ph:
                return {"ts": [], "rx": [], "tx": []}
            items = list(ph)
            return {
                "ts": [p[0] for p in items],
                "rx": [p[1] for p in items],
                "tx": [p[2] for p in items],
            }

    def prochistory(self) -> dict:
        """Zeit-Snapshots aller Prozesse pro Server (letzte 300 Punkte).

        Struktur: {server: [{ts, procs: [[name, container, rx, tx], ...]}, ...]}
        Fuer den eingefrorenen Hover-Tooltip, synchron zur Totals-History.
        """
        with self.lock:
            return {
                name: [
                    {"ts": ts, "procs": procs}
                    for (ts, procs) in list(self.proc_snaps.get(name, []))[-300:]
                ]
                for name in self.proc_snaps
            }


class StorageStore:
    """Persistente Füllstands-History für Pools/Filesysteme (JSON in data_dir).

    - h24: stündlicher Wert, max 24 Einträge (24 h)
    - d7:  täglicher Wert — der heutige Eintrag wird live gehalten (60-s-Ticks),
           beim Tageswechsel fixiert; max 7 Einträge
    - m1:  Tageswert über 32 Tage ("1 Monat" = 32 Tage) — heutiger Eintrag
           wird live gehalten, beim Tageswechsel fixiert; max 32 Einträge
    - m:   Monats-Endstand (letzter fixierter Tageswert beim Monatswechsel),
           max 12 Einträge (nur die letzten 12 Monate)
    - Ein Laufwerk, das nicht mehr sichtbar ist, BEHÄLT seine Daten
      (der User löscht sie explizit über die UI).
    - Protokolliert wird NUR, was der User per Toggle aktiviert hat (enabled).
    """

    def __init__(self, data_dir: str):
        self.data_dir = data_dir
        self.path = os.path.join(data_dir, "storage_history.json")
        self.lock = threading.Lock()
        self.data: dict = {"enabled": [], "pools": {}}
        self._load()

    def _load(self) -> None:
        try:
            with open(self.path, "r") as f:
                d = json.load(f)
            if isinstance(d, dict):
                self.data = {
                    "enabled": [k for k in (d.get("enabled") or [])
                                if isinstance(k, str)],
                    "pools": d.get("pools") or {},
                }
        except Exception:
            pass

    def _save(self) -> None:
        try:
            os.makedirs(self.data_dir, exist_ok=True, mode=0o777)
            tmp = self.path + ".tmp"
            with open(tmp, "w") as f:
                json.dump(self.data, f)
            os.replace(tmp, self.path)
        except OSError:
            pass  # kein Volume -> Daten leben nur im RAM, kein Crash

    # ------------------------------------------------------------------
    def toggle(self, key: str) -> bool:
        """Protokollierung für ein Laufwerk an/aus. Returns neuer Zustand."""
        with self.lock:
            if key in self.data["enabled"]:
                self.data["enabled"].remove(key)
                on = False
            else:
                self.data["enabled"].append(key)
                on = True
            self._save()
        return on

    def delete(self, key: str) -> None:
        """Laufwerk inkl. aller Daten löschen."""
        with self.lock:
            self.data["enabled"] = [k for k in self.data["enabled"] if k != key]
            self.data["pools"].pop(key, None)
            self._save()

    def tick(self, now: float, storage_map: dict) -> None:
        """60-s-Tick: protokollierte + sichtbare Laufwerke fortschreiben.

        Die Datei wird NUR bei persistenzrelevanten Ereignissen geschrieben
        (stündlicher h24-Punkt, Tages-/Monatswechsel inkl. 32-Tage-Reihe) —
        nicht bei jedem Tick.
        Der d7-Live-Wert bleibt im RAM minütlich aktuell (fuer die API/Graph).
        """
        persist = False
        with self.lock:
            for key in self.data["enabled"]:
                cur = storage_map.get(key)
                if cur is None:
                    continue  # Laufwerk nicht sichtbar -> Daten behalten
                entry = self.data["pools"].setdefault(key, {
                    "name": cur["name"], "server": cur["server"],
                    "type": cur.get("type", ""), "created": int(now),
                })
                entry["name"] = cur["name"]
                entry["server"] = cur["server"]
                entry["size"] = cur["size"]
                entry["used"] = cur["used"]
                if self._bump(entry, now):
                    persist = True
        if persist:
            self._save()

    def _bump(self, entry: dict, now: float) -> bool:
        """History fortschreiben. Returns True wenn persistenzrelevant."""
        now_i = int(now)
        persist = False
        # h24: stündlich (erster Punkt sofort, dann alle 3600 s)
        h = entry.setdefault("h24", [])
        if not h or now_i - h[-1][0] >= 3600:
            h.append([now_i, entry["used"]])
            del h[:-24]
            persist = True
        # d7: heutiger Eintrag live halten (RAM), beim Tageswechsel fixieren
        d = entry.setdefault("d7", [])
        today = time.localtime(now_i).tm_yday
        if d and len(d[-1]) > 2 and d[-1][2] == today:
            d[-1] = [now_i, entry["used"], today]
        else:
            d.append([now_i, entry["used"], today])
            del d[:-7]
            persist = True
        # m1: "1 Monat" = 32 Tage, gleiche Live-Logik wie d7. Beim ersten Lauf
        # aus den bereits vorhandenen Tageswerten (d7) vorbelegt, damit der
        # Monatsgraph sofort echte Daten zeigt statt einer Projektion.
        m1 = entry.get("m1")
        if m1 is None:
            m1 = [[p[0], p[1], p[2]] for p in d if len(p) > 2]
            entry["m1"] = m1
        # Tagesmarke nur lesen, wenn der letzte Punkt sie hat (verkürzte
        # [ts, used]-Punkte aus handgeänderter JSON dürfen nicht crashen)
        if m1 and len(m1[-1]) > 2 and m1[-1][2] == today:
            m1[-1] = [now_i, entry["used"], today]
        else:
            m1.append([now_i, entry["used"], today])
            del m1[:-32]
            persist = True
        # m: Monats-Endstand beim Monatswechsel übernehmen.
        # Baseline (erster Tick): last_month setzen, KEIN rückwirkender Wert.
        lt = time.localtime(now_i)
        month_key = f"{lt.tm_year}-{lt.tm_mon:02d}"
        if entry.get("last_month") is None:
            entry["last_month"] = month_key
        else:
            # Letzter FIXIERTER Tageswert aus einem vergangenen Monat =
            # Endstand des abgelaufenen Monats (einmal pro Monatswechsel)
            for dp in reversed(d[:-1]):
                dlt = time.localtime(dp[0])
                if f"{dlt.tm_year}-{dlt.tm_mon:02d}" != month_key:
                    if entry.get("last_month") != month_key:
                        entry.setdefault("m", []).append([now_i, dp[1]])
                        del entry["m"][:-12]
                        entry["last_month"] = month_key
                        persist = True
                    break
        return persist

    # ------------------------------------------------------------------
    def available_map(self, servers: list, snaps: dict) -> dict:
        """Aktuell sichtbare Laufwerke: key -> {name, server, type, size, used}."""
        out: dict = {}
        for s in servers:
            snap = snaps.get(s["name"])
            if not snap:
                continue
            for st in snap.get("storage", []):
                out[f"{s['name']}:{st['name']}"] = {
                    "name": st["name"], "server": s["name"],
                    "type": st.get("type", ""),
                    "size": st["size"], "used": st["used"],
                    # Dateibrowser-Hierarchie (falls der Agent sie liefert)
                    "path": st.get("path", st["name"]),
                    "parent": st.get("parent"),
                    "level": st.get("level", 0),
                }
        return out


class WebHandler(BaseHTTPRequestHandler):
    server_version = "NetMonWeb/1.0"

    def _send_bytes(self, code: int, body: bytes, ctype: str) -> None:
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):  # noqa: N802
        raw_path = self.path
        path = raw_path.split("?")[0]
        if path == "/api/dashboard":
            body = json.dumps(self.server.monitor.dashboard()).encode()
            self._send_bytes(200, body, "application/json")
            return
        if path == "/api/prochistory":
            body = json.dumps(self.server.monitor.prochistory()).encode()
            self._send_bytes(200, body, "application/json")
            return
        if path == "/api/storage":
            mon = self.server.monitor
            if mon.storage_store is None:
                self._send_bytes(503, b'{"error":"storage store unavailable"}',
                                 "application/json")
                return
            store = mon.storage_store
            with store.lock:
                enabled = list(store.data["enabled"])
                pools = dict(store.data["pools"])
            recorded: dict = {}
            now_i = int(time.time())
            for key, e in pools.items():
                # h24: letzter Punkt LIVE (aktueller Wert), damit der Graph
                # minuetlich aktuell ist — die Datei wird nur stuendlich
                # geschrieben (siehe tick/_bump persist-Flag)
                h24 = list(e.get("h24", []))
                if h24:
                    h24 = h24[:-1] + [[now_i, e.get("used", 0)]]
                recorded[key] = {
                    "name": e.get("name", key), "server": e.get("server", ""),
                    "type": e.get("type", ""), "size": e.get("size", 0),
                    "used": e.get("used", 0), "created": e.get("created", 0),
                    "h24": h24,
                    "d7": [[p[0], p[1]] for p in e.get("d7", [])],
                    "m1": [[p[0], p[1]] for p in e.get("m1", [])],
                    "m": e.get("m", e.get("w", [])),  # Monate (alt: Wochen)
                }
            body = json.dumps({
                "enabled": enabled,
                "recorded": recorded,
                "available": store.available_map(mon.servers, mon.snaps),
                "host_access": {
                    s["name"]: bool((mon.snaps.get(s["name"]) or {}).get("storage_host", True))
                    for s in mon.servers
                },
            }).encode()
            self._send_bytes(200, body, "application/json")
            return
        if path == "/api/terminal":
            mon = self.server.monitor
            term = getattr(mon, "term", None)
            if term is None:
                self._send_bytes(503, b'{"error":"terminal unavailable"}',
                                 "application/json")
                return
            body = json.dumps(term.status(mon.servers)).encode()
            self._send_bytes(200, body, "application/json")
            return
        if path == "/api/settings":
            mon = self.server.monitor
            writable = config_writable(mon.config_dir)
            src = _config_source(mon.config_dir)
            cfg_path = config_path(mon.config_dir)
            has_template = (src == "env"
                            and os.path.exists(cfg_path))
            # Diagnose (fuer Fehlersuche): Dateisystem-IDs + Schreib-Test
            dev_root = dev_cfg = None
            try:
                dev_root = os.stat("/").st_dev
            except OSError:
                pass
            try:
                os.makedirs(mon.config_dir, exist_ok=True, mode=0o777)
                dev_cfg = os.stat(mon.config_dir).st_dev
            except OSError:
                pass
            # Herkunft pro Server: config-Zeilen zuerst, dann env (Dedupe)
            # MCP: effektive Konfiguration (env gewinnt) + Laufzeitzustand
            mcp_cfg = resolve_mcp(mon.config_dir, os.environ)
            mcp_ctl = getattr(mon, "mcp", None)
            mcp_state = mcp_ctl.status() if mcp_ctl is not None else {}
            mcp_out = {
                "enabled": mcp_cfg["enabled"],
                "token": bool(mcp_cfg["token"]),          # Wert wird nie ausgeliefert
                "token_source": mcp_cfg["token_source"],  # env | file | ""
                "port": mcp_cfg["port"],
                "running": bool(mcp_state.get("running")),
                "tools": mcp_state.get("tools", 0),
                "path": mcp_state.get("path", "/mcp"),
                "error": mcp_state.get("error", ""),
                "file": settings_path(mon.config_dir),
                "writable": writable,
            }
            cfg_names = {s["name"] for s in mon.config_servers}
            servers_out = (
                [{"name": s["name"], "url": s.get("url"), "origin": "config"}
                 for s in mon.config_servers]
                + [{"name": s["name"], "url": s.get("url"), "origin": "env"}
                   for s in mon.env_servers if s["name"] not in cfg_names]
            )
            body = json.dumps({
                "path": cfg_path,
                "writable": writable,
                "source": src,
                "has_template": has_template,
                "diag": {"dev_root": dev_root, "dev_cfg": dev_cfg,
                         "mounted": dev_cfg is not None and dev_cfg != dev_root},
                "servers": servers_out,
                "mcp": mcp_out,
            }).encode()
            self._send_bytes(200, body, "application/json")
            return
        if path == "/api/process_history":
            from urllib.parse import parse_qs, unquote
            q = parse_qs(raw_path.split("?", 1)[1]) if "?" in raw_path else {}
            server = unquote((q.get("server") or [""])[0])
            proc = unquote((q.get("proc") or [""])[0])
            body = json.dumps(self.server.monitor.process_history(server, proc)).encode()
            self._send_bytes(200, body, "application/json")
            return
        if path in ("/", "/index.html"):
            path = "/index.html"
        if path.startswith("/") and not path.startswith("//"):
            fname = os.path.normpath(os.path.join(STATIC_DIR, path.lstrip("/")))
            if fname.startswith(STATIC_DIR) and os.path.isfile(fname):
                with open(fname, "rb") as f:
                    body = f.read()
                ctype = MIME.get(os.path.splitext(fname)[1], "application/octet-stream")
                # Cache-Busting: Versionsnummer in index.html einsetzen
                if fname.endswith("index.html"):
                    body = body.decode("utf-8").replace("@@VERSION@@", VERSION).encode("utf-8")
                self._send_bytes(200, body, ctype)
                return
        self._send_bytes(404, b"not found", "text/plain")

    def _apply_mcp(self, mon, req: dict) -> dict:
        """MCP-Block in settings.yaml speichern und sofort anwenden.

        Token-Semantik: fehlend/leer = bestehenden Token behalten,
        token_clear=True = gespeicherten Token entfernen. Ein gesetzter
        env-Token (MCP_TOKEN) gewinnt immer und wird nie ueberschrieben.
        """
        cur = load_settings(mon.config_dir).get("mcp")
        cur = cur if isinstance(cur, dict) else {}
        enabled = req.get("enabled")
        block: dict = {"enabled": bool(enabled) if isinstance(enabled, bool)
                       else bool(cur.get("enabled", True))}
        if req.get("token_clear") is True:
            block["token"] = ""
        else:
            tok = req.get("token")
            block["token"] = (tok.strip() if isinstance(tok, str) and tok.strip()
                              else str(cur.get("token") or ""))
        path = update_settings(mon.config_dir, {"mcp": block})
        cfg = resolve_mcp(mon.config_dir, os.environ)
        ctl = getattr(mon, "mcp", None)
        if ctl is None:
            return {"mcp_file": path,
                    "mcp": {"running": False, "port": cfg["port"],
                            "enabled": cfg["enabled"], "error": "MCP controller unavailable",
                            "token_source": cfg["token_source"]}}
        state = ctl.apply(cfg["enabled"], cfg["token"])
        return {"mcp_file": path,
                "mcp": {**state, "enabled": cfg["enabled"],
                        "token_source": cfg["token_source"]}}

    def do_POST(self):  # noqa: N802
        path = self.path.split("?")[0]
        if path == "/api/terminal/login":
            mon = self.server.monitor
            term = getattr(mon, "term", None)
            if term is None:
                self._send_bytes(503, b'{"error":"terminal unavailable"}',
                                 "application/json")
                return
            try:
                length = int(self.headers.get("Content-Length") or 0)
                data = json.loads(self.rfile.read(length).decode() or "{}")
            except Exception:  # noqa: BLE001 - defensiv
                data = {}
            if term.check_login(str(data.get("user") or ""),
                                str(data.get("pass") or "")):
                self._send_bytes(200, b'{"ok":true}', "application/json")
            else:
                self._send_bytes(401,
                                 b'{"error":"invalid credentials"}',
                                 "application/json")
            return
        if path == "/api/terminal":
            mon = self.server.monitor
            term = getattr(mon, "term", None)
            if term is None:
                self._send_bytes(503, b'{"error":"terminal unavailable"}',
                                 "application/json")
                return
            try:
                length = int(self.headers.get("Content-Length") or 0)
                data = json.loads(self.rfile.read(length).decode() or "{}")
                err = term.set_targets(data.get("targets") or [])
                if err:
                    self._send_bytes(400, json.dumps(
                        {"error": err}).encode(), "application/json")
                    return
            except Exception as e:  # noqa: BLE001 - defensiv
                self._send_bytes(400, json.dumps(
                    {"error": f"invalid request: {e}"}).encode(),
                    "application/json")
                return
            body = json.dumps(term.status(mon.servers)).encode()
            self._send_bytes(200, body, "application/json")
            return
        if path == "/api/storage":
            mon = self.server.monitor
            if mon.storage_store is None:
                self._send_bytes(503, b'{"error":"storage store unavailable"}',
                                 "application/json")
                return
            try:
                length = int(self.headers.get("Content-Length") or 0)
                data = json.loads(self.rfile.read(length).decode() or "{}")
            except (ValueError, OSError):
                self._send_bytes(400, b'{"error":"invalid body"}', "application/json")
                return
            action = data.get("action")
            key = str(data.get("key") or "")
            if not key:
                self._send_bytes(400, b'{"error":"key required"}', "application/json")
                return
            if action == "toggle":
                on = mon.storage_store.toggle(key)
                self._send_bytes(200, json.dumps({"ok": True, "enabled": on}).encode(),
                                 "application/json")
                return
            if action == "delete":
                mon.storage_store.delete(key)
                self._send_bytes(200, b'{"ok":true}', "application/json")
                return
            self._send_bytes(400, b'{"error":"unknown action"}', "application/json")
            return
        if path == "/api/ingest":
            mon = self.server.monitor
            # Ohne Token waere der Endpunkt eine offene Einladung: jeder im LAN
            # koennte einen Host mit erfundenen Werten einspeisen.
            if not mon.token:
                self._send_bytes(401, json.dumps({
                    "error": "push ingest disabled",
                    "hint": "set AGENT_TOKEN on the NetSpy web container - "
                            "without a token a push cannot be trusted",
                }).encode(), "application/json")
                return
            given = (self.headers.get("X-Agent-Token") or "").strip()
            if not hmac.compare_digest(given, mon.token):
                self._send_bytes(401, json.dumps({
                    "error": "invalid agent token (header X-Agent-Token)",
                }).encode(), "application/json")
                return
            try:
                length = int(self.headers.get("Content-Length") or 0)
                if length > 2_000_000:
                    raise ValueError("payload too large")
                payload = json.loads(self.rfile.read(length).decode() or "{}")
            except (ValueError, OSError) as e:
                self._send_bytes(400, json.dumps(
                    {"error": f"invalid body: {e}"}).encode(), "application/json")
                return
            if not isinstance(payload, dict):
                self._send_bytes(400, b'{"error":"payload must be an object"}',
                                 "application/json")
                return
            name = str(payload.get("hostname") or "").strip()
            if not name:
                self._send_bytes(400, b'{"error":"hostname required"}',
                                 "application/json")
                return
            snap = push_snapshot(payload)
            with mon.lock:
                mon.pushed[name] = (time.monotonic(), snap)
            known = any(s["name"] == name for s in mon.servers)
            body = {"ok": True, "host": name, "registered": known,
                    "received": snap["ts"]}
            if not known:
                body["hint"] = (f'add "{name}=push" to the server list '
                                f"(Settings tab or servers.yaml) so the host "
                                f"shows up in the dashboard")
            self._send_bytes(200, json.dumps(body).encode(), "application/json")
            return
        if path == "/api/settings":
            mon = self.server.monitor
            try:
                length = int(self.headers.get("Content-Length") or 0)
                data = json.loads(self.rfile.read(length).decode() or "{}")
            except (ValueError, OSError):
                self._send_bytes(400, b'{"error":"invalid body"}', "application/json")
                return
            servers = data.get("servers")
            mcp_req = data.get("mcp")
            if servers is None and mcp_req is None:
                self._send_bytes(400, b'{"error":"nothing to save (servers or mcp)"}',
                                 "application/json")
                return
            if servers is not None and not isinstance(servers, list):
                self._send_bytes(400, b'{"error":"servers must be a list"}',
                                 "application/json")
                return
            if mcp_req is not None and not isinstance(mcp_req, dict):
                self._send_bytes(400, b'{"error":"mcp must be an object"}',
                                 "application/json")
                return
            cleaned = []
            for s in (servers or []):
                if not isinstance(s, dict):
                    continue
                name = str(s.get("name") or "").strip()
                if not name:
                    continue
                url = s.get("url")
                cleaned.append({"name": name, "url": (url or None)})
            # Eine leere Liste ist erlaubt: die Config wird geleert, die
            # env-Server bleiben aktiv (merge_servers faellt auf sie zurueck).
            if not config_writable(mon.config_dir):
                hint = (
                    f"Config folder {mon.config_dir} is not a mounted volume "
                    "(saving there would not survive an update). Mount a "
                    "volume — in the docker-compose.yml of the NetSpy web "
                    "container add (Unraid example, create the directory first):\n\n"
                    "    volumes:\n"
                    "      - /mnt/user/appdata/netspy:/netspy\n\n"
                    "The /netspy/config subfolder (and later e.g. /netspy/data) "
                    "is created automatically by the container.\n"
                    "For other systems e.g.:\n"
                    "      - /opt/netspy:/netspy\n\n"
                    "Then recreate the container (docker compose up -d / "
                    "redeploy the stack). The server list is stored as "
                    "human-editable servers.yaml. Without a volume the "
                    "SERVERS environment variable keeps working (fallback)."
                )
                self._send_bytes(409, json.dumps({
                    "error": "config dir is not a mounted volume", "hint": hint
                }).encode(), "application/json")
                return
            saved = {}
            try:
                if servers is not None:
                    path = save_servers(cleaned, mon.config_dir)
                    # Env-Server bleiben unveraendert; die Datei enthaelt nur die
                    # uebermittelten (config-)Zeilen
                    mon.config_servers = cleaned
                    mon.set_servers(merge_servers(mon.env_servers, cleaned))
                    saved["path"] = path
                if mcp_req is not None:
                    saved.update(self._apply_mcp(mon, mcp_req))
            except OSError as e:
                self._send_bytes(500, json.dumps({
                    "error": f"save failed: {e}",
                    "hint": "Volume nicht schreibbar? Siehe /api/settings.",
                }).encode(), "application/json")
                return
            except Exception as e:  # noqa: BLE001 - defensiv: nie den Handler-Thread killen
                self._send_bytes(500, json.dumps({
                    "error": f"apply failed: {e}",
                }).encode(), "application/json")
                return
            self._send_bytes(200, json.dumps({"ok": True, **saved}).encode(),
                             "application/json")
            return
        self._send_bytes(404, b"not found", "text/plain")

    def log_message(self, *args):  # still
        pass


def start_web(monitor: Monitor, port: int = 8090) -> ThreadingHTTPServer:
    threading.Thread(target=monitor.poll_loop, daemon=True).start()
    server = ThreadingHTTPServer(("0.0.0.0", port), WebHandler)
    server.daemon_threads = True
    server.monitor = monitor
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def resolve_config_dir(env_dir: str) -> str:
    """CONFIG_DIR-Env, sonst automatisch erkennen:
    - /netspy gemountet (neu, Unterordner-Struktur)  -> /netspy/config
    - /config gemountet (alte Composes)               -> /config
    - sonst Default /netspy/config (Warnung via UI).
    Gibt immer einen Pfad zurueck; das Verzeichnis wird bei Bedarf
    (config_writable/save_servers) automatisch angelegt."""
    if env_dir:
        return env_dir
    root_dev = 0
    try:
        root_dev = os.stat("/").st_dev
    except OSError:
        pass
    for cand in ("/netspy", "/config"):
        try:
            if os.path.isdir(cand) and os.stat(cand).st_dev != root_dev:
                return cand + "/config" if cand == "/netspy" else cand
        except OSError:
            continue
    return "/netspy/config"


TEMPLATE = """# NetSpy - Server configuration
# Managed by the NetSpy web container (Settings tab); also human-editable.
# Servers listed here win over the SERVERS environment variable.
#
# Format: a list of servers the dashboard monitors:
#   url: 'local'          = sample this host directly (web role)
#   url: http://host:8091 = agent API of another host (e.g. TrueNAS)
#
# Examples (commented out - add here or via the settings UI):
# - name: Main
#   url: local
# - name: Remote
#   url: http://10.10.10.20:8091
"""


def init_config_template(config_dir: str) -> bool:
    """Legt beim Start eine leere servers.yaml-Vorlage an — NUR wenn ein
    Volume gemountet ist (sonst wuerde sie im Container-Layer landen und
    ein Update nicht ueberleben). Rueckgabe: True wenn geschrieben.

    Eine reine Kommentar-Datei ist fuer load_servers ungueltig -> die
    SERVERS-Umgebungsvariable bleibt aktiv, bis echte Eintraege folgen."""
    if not config_writable(config_dir):
        return False
    path = config_path(config_dir)
    if os.path.exists(path):
        return False
    try:
        os.makedirs(config_dir, exist_ok=True, mode=0o777)
        tmp = path + ".tmp"
        with open(tmp, "w") as f:
            f.write(TEMPLATE)
        os.chmod(tmp, 0o666)
        os.replace(tmp, path)
        return True
    except OSError:
        return False


def _config_source(config_dir: str) -> str:
    """'file' wenn eine valide Server-Liste in yaml/json liegt, sonst 'env'."""
    txt = _read_file(config_path(config_dir))
    if txt is not None:
        try:
            import yaml
            if _valid_servers(yaml.safe_load(txt)):
                return "file"
        except Exception:
            pass
    txt = _read_file(config_legacy_path(config_dir))
    if txt is not None:
        try:
            if _valid_servers(json.loads(txt)):
                return "file"
        except Exception:
            pass
    return "env"


# ---------------------------------------------------------------------------
# Web-Terminal (ttyd): SSH-Zugriff auf die Ziel-Hosts aus dem Dashboard.
# ---------------------------------------------------------------------------
def _suggested_host(url) -> str:
    """SSH-Host-Vorschlag aus einer Monitoring-Server-URL.

    'http://192.168.2.100:8091' -> '192.168.2.100' (der API-Port ist nicht
    der SSH-Port). local/null -> 'localhost' (der eigene Host).
    """
    if not url or not str(url).strip() or str(url).strip().lower() == "local":
        return "localhost"
    u = str(url).strip()
    for pre in ("http://", "https://", "ssh://"):
        if u.startswith(pre):
            u = u[len(pre):]
            break
    u = u.split("/", 1)[0]
    if u.startswith("["):  # IPv6
        return u[1:].split("]")[0] or "localhost"
    return u.split(":", 1)[0] or "localhost"


class TerminalManager:
    """Verwaltet ttyd-Instanzen (eine pro Ziel) + Terminal-Konfig.
    - Konfig: <data_dir>/terminal.json (Ziele: Name/Host/User/Key-Datei)
    - Private Keys: <data_dir>/ssh/<name> (chmod 600). Keys werden NIE im
      Klartext an die API zurueckgegeben — nur has_key.
    - Passwoerter werden bewusst NICHT gespeichert: ohne hinterlegten Key
      fragt ssh im Terminal interaktiv nach dem Passwort — das ist der
      Zugriffsschutz der Ziele selbst.
    - Login-Schutz der Terminal-UI: TTYD_USER + TTYD_PASS (env) — das
      Dashboard (Settings etc.) bleibt offen, aber der Terminal-Tab zeigt
      erst nach diesem Login die iframes. Der Login laeuft ueber die
      NetSpy-API (gleiche Origin, kein iframe-Basic-Auth-Problem).
    - ttyd selbst laeuft OHNE eigene Auth auf Host-Ports 7681+ (private
      LAN; siehe README-Warnung).
    """

    BASE_PORT = 7681

    def __init__(self, data_dir: str, ttyd_user: str = "", ttyd_pass: str = ""):
        self.data_dir = data_dir
        self.ssh_dir = os.path.join(data_dir, "ssh")
        # ssh_dir IMMER anlegen (auch ohne hinterlegte Keys): sonst kann ssh
        # die known_hosts-Datei nie schreiben und fragt bei JEDER neuen
        # Verbindung erneut nach dem Host-Key ("Are you sure ...?").
        try:
            os.makedirs(self.ssh_dir, exist_ok=True, mode=0o700)
        except OSError:
            pass
        self.cfg_path = os.path.join(data_dir, "terminal.json")
        self.ttyd_user = ttyd_user
        self.ttyd_pass = ttyd_pass
        self.lock = threading.Lock()
        self.targets: list = []   # [{"name","host","user","key"|None,"port"}]
        self.procs: dict = {}     # name -> subprocess.Popen
        self.error = ""
        self._load()
        self.restart()

    # -- Konfig -------------------------------------------------------------
    def enabled(self) -> bool:
        return bool(self.ttyd_user and self.ttyd_pass)

    def check_login(self, user: str, pw: str) -> bool:
        """Prueft die Terminal-Zugangsdaten gegen die env-Variablen."""
        if not self.enabled():
            return False
        return (hmac.compare_digest(user or "", self.ttyd_user)
                and hmac.compare_digest(pw or "", self.ttyd_pass))

    def _load(self) -> None:
        try:
            with open(self.cfg_path) as f:
                d = json.load(f)
            for t in d.get("targets") or []:
                if not (t.get("name") and t.get("host") and t.get("user")):
                    continue
                self.targets.append({
                    "name": str(t["name"])[:40], "host": str(t["host"])[:120],
                    "user": str(t["user"])[:40],
                    "key": (str(t["key"]) if t.get("key") else None),
                    "port": self.BASE_PORT + len(self.targets),
                })
        except Exception:
            pass

    def _save(self) -> None:
        try:
            os.makedirs(self.data_dir, exist_ok=True, mode=0o777)
            payload = {"targets": [
                {"name": t["name"], "host": t["host"], "user": t["user"],
                 "key": t["key"]} for t in self.targets]}
            tmp = self.cfg_path + ".tmp"
            with open(tmp, "w") as f:
                json.dump(payload, f)
            os.replace(tmp, self.cfg_path)
        except OSError:
            pass

    @staticmethod
    def _safe_name(name: str) -> str:
        return re.sub(r"[^a-zA-Z0-9_-]", "_", name)[:60] or "key"

    def _key_path(self, fname: str) -> str:
        return os.path.join(self.ssh_dir, fname)

    # -- Ziele + Keys speichern ---------------------------------------------
    def set_targets(self, targets: list) -> str:
        """Speichert Ziele und Keys, startet die ttyd-Instanzen neu.

        Returns Fehlerstring oder '' bei Erfolg. Key-Regeln pro Ziel:
        - 'key' gesetzt        -> Key-Datei schreiben (ersetzen)
        - 'delete_key': true   -> bestehende Key-Datei loeschen
        - beides leer          -> vorhandener Key bleibt erhalten
        """
        clean = []
        try:
            with self.lock:
                old = {t["name"].lower(): t for t in self.targets}
                for i, t in enumerate(targets or []):
                    name = str((t.get("name") or "").strip())[:40]
                    host = str((t.get("host") or "").strip())[:120]
                    user = str((t.get("user") or "").strip())[:40]
                    if not (name and host and user):
                        return f"Target {i + 1}: name, host and user are required"
                    if re.search(r"[\s;|&`$]", host) or "/" in host:
                        return f"Target {name}: invalid host"
                    keyfile = None
                    prev = old.get(name.lower())
                    if t.get("key"):
                        keyfile = self._safe_name(name)
                        try:
                            os.makedirs(self.ssh_dir, exist_ok=True, mode=0o700)
                            p = self._key_path(keyfile)
                            with open(p, "w") as f:
                                f.write(str(t["key"]).strip() + "\n")
                            os.chmod(p, 0o600)
                        except OSError as e:
                            return f"Target {name}: could not store key ({e})"
                    elif t.get("delete_key") and prev and prev.get("key"):
                        try:
                            os.remove(self._key_path(prev["key"]))
                        except OSError:
                            pass
                    elif prev and prev.get("key"):
                        keyfile = prev["key"]
                    clean.append({"name": name, "host": host, "user": user,
                                 "key": keyfile})
                for i, t in enumerate(clean):
                    t["port"] = self.BASE_PORT + i
                self.targets = clean
                self._save()
        except Exception as e:  # noqa: BLE001 - defensiv
            return f"Speichern fehlgeschlagen: {e}"
        self.restart()
        return ""

    # -- ttyd-Prozesse -------------------------------------------------------
    @staticmethod
    def _remote_cmd(name: str) -> str:
        """Kommando, das per SSH auf dem Zielhost laeuft (persistente tmux-Session).

        REIHENFOLGE IST ENTSCHEIDEND: "mouse" ist eine SERVER-Option. Steht der
        tmux-Server noch nicht, verpufft ein "set -g mouse on" in einem Server,
        der sich mangels Sessions sofort wieder beendet - die danach gestartete
        Session lief mit mouse off. Dann haelt tmux die Ausgabe in seinem eigenen
        Scrollback, das Mausrad scrollte nur die paar Zeilen im eigenen
        xterm-Puffer ("scrollt nur die letzten Befehle"). Genau so war der Fix
        aus v0.7.32 gebaut - am 09.10.2026 erneut gemeldet. Deshalb: Server +
        Session ZUERST anlegen (idempotent, -d), danach die Option setzen.
        -g setzt sie global, gilt also auch fuer bestehende Sessions und beim
        Wiederverbinden (-A). Ohne tmux: normale Login-Shell.
        """
        safe = TerminalManager._safe_name(name)
        return ("command -v tmux >/dev/null 2>&1 && { "
                f"tmux new -d -s ns-{safe} 2>/dev/null; "
                "tmux set -g mouse on 2>/dev/null; } ; "
                f"tmux new -A -s ns-{safe} || exec bash -l")

    def _spawn(self, t: dict) -> subprocess.Popen:
        # Persistente Session: tmux auf dem Zielhost (falls vorhanden) — die
        # Verbindung ueberlebt Tab-Wechsel und Browser-Reloads. Ohne tmux:
        # normale Login-Shell. Passwort-Auth bleibt interaktiv (ssh -t).
        remote = self._remote_cmd(t["name"])
        cmd = ["ttyd", "-p", str(t["port"]),
               # -W (--writable): OHNE dieses Flag startet ttyd read-only und
               # verwirft jede Eingabe ("Terminal nimmt nichts an")!
               "-W",
               "ssh", "-t",
               "-o", "UserKnownHostsFile=" + self._key_path("known_hosts"),
               # accept-new: Host-Keys werden automatisch in known_hosts
               # gespeichert (kein "Are you sure?"-Prompt mehr bei jeder
               # neuen Verbindung); bei GEÄNDERTEN Keys schlägt es fehl.
               "-o", "StrictHostKeyChecking=accept-new",
               "-o", "ConnectTimeout=10",
               "-o", "ServerAliveInterval=30"]
        if t["key"]:
            cmd += ["-i", self._key_path(t["key"])]
        cmd += [f"{t['user']}@{t['host']}", remote]
        return subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL)

    def restart(self) -> None:
        """Beendet alle ttyd-Instanzen und startet sie neu (wenn aktiviert)."""
        with self.lock:
            for p in self.procs.values():
                try:
                    p.terminate()
                except Exception:
                    pass
            self.procs = {}
            self.error = ""
            if not self.enabled():
                if self.targets:
                    self.error = ("TTYD_USER/TTYD_PASS not set — "
                                  "terminal disabled (security)")
                return
            if not self.targets:
                return
            if shutil.which("ttyd") is None:
                self.error = "ttyd binary missing in image"
                return
            for t in self.targets:
                try:
                    p = self._spawn(t)
                    # Kurzer Poll: Port belegt / ttyd defekt -> sofort melden
                    time.sleep(0.25)
                    if p.poll() is not None:
                        self.error = (f"{t['name']}: ttyd exited ({p.poll()}) — "
                                      f"port {t['port']} already in use?")
                    else:
                        self.procs[t["name"]] = p
                except Exception as e:  # noqa: BLE001
                    self.error = f"{t['name']}: {e}"

    def status(self, monitor_servers: list | None = None) -> dict:
        """Ziel-Status. Wenn monitor_servers uebergeben wird, enthaelt die
        Liste zusaetzlich Auto-Vorschlaege: Monitoring-Server, die noch KEIN
        SSH-Ziel haben, erscheinen als suggested-Zeile (user leer, host aus
        der Server-URL). Der User traegt nur noch den Benutzernamen ein und
        speichert — dann wird die Zeile beim naechsten Speichern ein echtes
        Ziel. suggested-Zeilen haben port 0 und werden nie gespawnt."""
        with self.lock:
            existing = {t["name"].lower() for t in self.targets}
            out = [
                {"name": t["name"], "host": t["host"], "user": t["user"],
                 "has_key": bool(t["key"]), "port": t["port"],
                 "running": bool(self.procs.get(t["name"])
                                 and self.procs[t["name"]].poll() is None)}
                for t in self.targets
            ]
            for s in monitor_servers or []:
                nm = str((s or {}).get("name") or "").strip()
                if not nm or nm.lower() in existing:
                    continue
                out.append({
                    "name": nm, "host": _suggested_host(s.get("url")),
                    "user": "", "has_key": False, "port": 0,
                    "running": False, "suggested": True,
                })
            return {
                "enabled": self.enabled(),
                "error": self.error,
                "targets": out,
            }

    def shutdown(self) -> None:
        for p in self.procs.values():
            try:
                p.terminate()
            except Exception:
                pass
        self.procs = {}


def log_startup(monitor, servers, config_dir: str, web_port: int,
                agent_port: int, mcp_cfg: dict, mcp_state: dict) -> None:
    """One block in `docker logs` that says what runs, where and with what.

    Docker logs are the first place to look when a container misbehaves, so the
    effective start-up state is printed once: the addresses, whether the MCP
    endpoint is on or off (and where its token came from), which config source
    is in use and which servers are polled. All of it derived from the live
    objects, not from a second guess at the environment.
    """
    ips = local_ipv4()
    host = ips[0] if ips else "127.0.0.1"
    more = f" (+ {', '.join(ips[1:])})" if len(ips) > 1 else ""
    cfg_path = config_path(config_dir)
    settings = settings_path(config_dir)
    files = []
    for label, path in (("settings.yaml", settings), ("servers.yaml", cfg_path)):
        files.append(f"{label} {'ok' if os.path.exists(path) else 'missing'}")
    writable = "writable" if config_writable(config_dir) else "READ-ONLY"
    docker_sock = os.environ.get("DOCKER_SOCK", "/var/run/docker.sock") or "off"

    port = mcp_cfg.get("port", 0)
    source = mcp_cfg.get("token_source", "")
    if mcp_state.get("running"):
        mcp = (f"on  -> http://{host}:{port}/mcp  "
               f"({mcp_state.get('tools', 0)} read-only tools, token from "
               f"{'env MCP_TOKEN' if source == 'env' else 'settings.yaml'})")
    elif mcp_state.get("error"):
        mcp = f"ERROR - {mcp_state['error']}"
    elif not mcp_cfg.get("token"):
        mcp = f"off - no token configured (set MCP_TOKEN or use the Settings tab), port {port} free"
    else:
        mcp = f"off - switched off in the Settings tab, port {port} free"

    agent = (f"http://{host}:{agent_port}  ('local' sampler in SERVERS)"
             if monitor.sampler is not None
             else "not started (no 'local' entry in SERVERS)")
    listing = ", ".join(f"{s['name']}={s.get('url') or 'local'}" for s in servers) or "none"

    print(f"[netspy] NetSpy {VERSION} - read-only network monitor  (pid {os.getpid()})", flush=True)
    print(f"[netspy] dashboard : http://{host}:{web_port}{more}  "
          f"- no auth, keep it on the private LAN", flush=True)
    print(f"[netspy] agent api : {agent}", flush=True)
    print(f"[netspy] mcp       : {mcp}", flush=True)
    print(f"[netspy] config    : {config_dir}  ({', '.join(files)}, {writable})", flush=True)
    print(f"[netspy] servers   : {len(servers)} -> {listing}", flush=True)
    print(f"[netspy] docker     : {docker_sock}", flush=True)
    print(f"[netspy] ready - open http://{host}:{web_port}", flush=True)


def main() -> None:
    config_dir = resolve_config_dir(os.environ.get("CONFIG_DIR", ""))
    env_servers = parse_servers(os.environ.get("SERVERS", ""))
    config_servers = _config_servers_list(config_dir)
    servers = merge_servers(env_servers, config_servers)
    token = os.environ.get("AGENT_TOKEN", "")
    mon = Monitor(
        servers,
        uplink=os.environ.get("UPLINK", ""),
        docker_sock=os.environ.get("DOCKER_SOCK", "/var/run/docker.sock"),
        token=token,
        config_dir=config_dir,
        env_servers=env_servers,
        config_servers=config_servers,
    )
    # Storage-History (Füllstände) — data-Ordner neben config (/netspy/data)
    data_dir = os.path.join(os.path.dirname(config_dir.rstrip("/")) or "/", "data")
    mon.storage_store = StorageStore(data_dir)
    # Web-Terminal (ttyd): SSH auf die Ziele (eine ttyd-Instanz pro Ziel).
    # TTYD_USER/TTYD_PASS schuetzen den Terminal-Tab (Login vor den iframes).
    mon.term = TerminalManager(
        data_dir,
        ttyd_user=os.environ.get("TTYD_USER", ""),
        ttyd_pass=os.environ.get("TTYD_PASS", ""),
    )
    # Beim Start: leere servers.yaml-Vorlage anlegen (nur bei gemountetem
    # Volume) — sichtbarer Beweis auf dem Host, dass der Pfad korrekt ist.
    if init_config_template(config_dir):
        print(f"[config] created an empty template at {config_path(config_dir)}", flush=True)
    # MCP (nur lesend): Token aus MCP_TOKEN (env) oder settings.yaml,
    # Toggle aus den Settings. apply() startet/stoppt auch zur Laufzeit.
    mcp_cfg = resolve_mcp(config_dir, os.environ)
    mon.mcp = McpController(mon, port=mcp_cfg["port"])
    mcp_state = mon.mcp.apply(mcp_cfg["enabled"], mcp_cfg["token"])

    web_port = int(os.environ.get("WEB_PORT", "8090"))
    agent_port = int(os.environ.get("AGENT_PORT", "8091"))
    start_web(mon, port=web_port)

    # Web-Rolle stellt zusaetzlich eine Agent-API bereit, wenn lokal gesampelt wird
    if mon.sampler is not None:
        start_agent(mon.sampler, port=agent_port, token=token)

    log_startup(mon, servers, config_dir, web_port, agent_port,
                mcp_cfg, mcp_state)
    while True:
        time.sleep(3600)
