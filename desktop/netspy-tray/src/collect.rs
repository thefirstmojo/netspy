//! Host metrics for the tray agent.
//!
//! This is a 1:1 port of the server-side Linux agent (`app/agent.py`) so the
//! dashboard shows exactly the same numbers — per process network included:
//! socket counters from `ss -tinpe`, deltas per socket inode, rate caps against
//! the real uplink, EMA smoothing, activity decay, per-process disk I/O and
//! per-process CPU/RAM. Nothing is reduced.
//!
//! Reading `/proc` directly (no sysinfo/sysstat crates) keeps the binary small
//! and the numbers identical to the container agent.

use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PROC: &str = "/proc";
const EMA: f64 = 0.5;
const DECAY_S: f64 = 6.0;
const RATE_CAP: f64 = 50e9;
const RING: usize = 10;
const STORAGE_TTL_S: f64 = 60.0;
const ROUTE_TTL_S: f64 = 30.0;

/// Pseudo filesystems carry no fill level worth showing.
const SKIP_FS: &[&str] = &[
    "tmpfs", "overlay", "proc", "sysfs", "devtmpfs", "udev", "shm", "cgroup",
    "cgroup2", "devpts", "mqueue", "fusectl", "securityfs", "debugfs", "tracefs",
    "bpf", "autofs", "squashfs", "ramfs", "pstore", "binfmt_misc", "configfs",
    "rpc_pipefs", "nsfs", "rootfs", "efivarfs",
];

#[derive(Clone, Copy, Default, Debug)]
struct Rate {
    rx: f64,
    tx: f64,
}

#[derive(Clone, Debug)]
struct Sock {
    pid: u32,
    rx: f64,
    tx: f64,
    lport: u16,
    raddr: String,
    estab: bool,
}

/// One sampling result: the agent payload plus the few numbers the tray shows.
pub struct Snapshot {
    pub payload: Value,
    pub cpu: f64,
    pub mem_used: u64,
    pub mem_total: u64,
    pub rx: f64,
    pub tx: f64,
    pub processes: usize,
    pub ss_ok: bool,
    pub ss_error: Option<String>,
}

pub struct Collector {
    version: String,
    hostname: String,
    uplink_cfg: Vec<String>,

    t0: Instant,
    last_mono: Option<f64>,

    prev_iface: HashMap<String, (u64, u64)>,
    prev_ss: HashMap<u64, Sock>,
    comm: HashMap<u32, String>,
    routes: Vec<String>,
    routes_ts: Option<f64>,

    ema: HashMap<String, Rate>,
    active: HashMap<String, f64>,
    ema_rest: Option<Rate>,

    disk_prev: HashMap<u32, (u64, u64)>,
    disk_ema: HashMap<String, Rate>,
    disk_active: HashMap<String, f64>,
    disk_ring: HashMap<String, VecDeque<(f64, f64)>>,

    cpu_tot_prev: Option<(f64, f64)>,
    cpu_prev: HashMap<u32, f64>,
    sys_ema: HashMap<u32, f64>,
    sys_active: HashMap<u32, f64>,
    sys_ring: HashMap<u32, VecDeque<f64>>,
    host_ring: VecDeque<f64>,
    ncpu: f64,

    ss_ok: bool,
    ss_error: Option<String>,

    storage: Vec<Value>,
    storage_ts: Option<f64>,
    storage_host: bool,
}

impl Collector {
    pub fn new(version: &str, hostname: &str, uplink_cfg: Vec<String>) -> Collector {
        Collector {
            version: version.to_string(),
            hostname: hostname.to_string(),
            uplink_cfg,
            t0: Instant::now(),
            last_mono: None,
            prev_iface: HashMap::new(),
            prev_ss: HashMap::new(),
            comm: HashMap::new(),
            routes: Vec::new(),
            routes_ts: None,
            ema: HashMap::new(),
            active: HashMap::new(),
            ema_rest: None,
            disk_prev: HashMap::new(),
            disk_ema: HashMap::new(),
            disk_active: HashMap::new(),
            disk_ring: HashMap::new(),
            cpu_tot_prev: None,
            cpu_prev: HashMap::new(),
            sys_ema: HashMap::new(),
            sys_active: HashMap::new(),
            sys_ring: HashMap::new(),
            host_ring: VecDeque::new(),
            ncpu: 1.0,
            ss_ok: false,
            ss_error: None,
            storage: Vec::new(),
            storage_ts: None,
            storage_host: true,
        }
    }

    fn mono(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    /// One sampling tick. Call roughly once per second; the first call only
    /// primes the counters (every rate is 0 then, exactly like the agent).
    pub fn tick(&mut self) -> Snapshot {
        let mono = self.mono();
        let dt = match self.last_mono {
            Some(p) => mono - p,
            None => 0.0,
        };
        self.last_mono = Some(mono);

        let ifaces = read_net_dev();
        let ss = self.run_ss();
        let ss_ok = ss.is_some();

        // --- Interface-Raten ------------------------------------------------
        let mut iface_rates: HashMap<String, (f64, f64, bool)> = HashMap::new();
        for (name, (rx, tx)) in ifaces.iter() {
            if name == "lo" {
                continue;
            }
            let up = self.is_uplink(name, &ifaces);
            match self.prev_iface.get(name) {
                Some(prev) if dt > 0.0 => {
                    let r = ((*rx as f64 - prev.0 as f64) / dt).max(0.0);
                    let t = ((*tx as f64 - prev.1 as f64) / dt).max(0.0);
                    iface_rates.insert(name.clone(), (r, t, up));
                }
                _ => {
                    iface_rates.insert(name.clone(), (0.0, 0.0, up));
                }
            }
        }
        self.prev_iface = ifaces;

        // --- Host-Summe = nur die Uplink-Interfaces -------------------------
        let mut tot_rx = 0.0;
        let mut tot_tx = 0.0;
        for (r, t, up) in iface_rates.values() {
            if *up {
                tot_rx += r;
                tot_tx += t;
            }
        }
        let link_cap = tot_rx + tot_tx;

        // --- Prozess-Raten aus den Socket-Zählern ---------------------------
        let mut raw: HashMap<String, Rate> = HashMap::new();
        let mut conns: HashMap<String, u64> = HashMap::new();
        let mut live_pids: Vec<u32> = Vec::new();
        if let Some(ss_map) = ss.as_ref() {
            for (ino, s) in ss_map.iter() {
                live_pids.push(s.pid);
                let prev = match self.prev_ss.get(ino) {
                    Some(p) => p,
                    None => continue,
                };
                if dt <= 0.0 {
                    continue;
                }
                let mut drx = ((s.rx - prev.rx) / dt).max(0.0);
                let mut dtx = ((s.tx - prev.tx) / dt).max(0.0);
                if drx > RATE_CAP {
                    drx = 0.0;
                }
                if dtx > RATE_CAP {
                    dtx = 0.0;
                }
                if link_cap > 0.0 {
                    drx = drx.min(link_cap);
                    dtx = dtx.min(link_cap);
                }
                if tot_rx > 0.0 {
                    drx = drx.min(tot_rx);
                }
                if tot_tx > 0.0 {
                    dtx = dtx.min(tot_tx);
                }
                if drx <= 0.0 && dtx <= 0.0 {
                    continue;
                }
                let name = self.display_name(s.pid, &s.raddr, s.lport);
                let e = raw.entry(name).or_insert(Rate::default());
                e.rx += drx;
                e.tx += dtx;
            }
            self.prev_ss = ss_map.clone();

            // --- offene Verbindungen (ESTAB) pro Prozess -------------------
            for s in ss_map.values() {
                if !(s.estab && s.pid > 0) {
                    continue;
                }
                let nm = self.display_name(s.pid, &s.raddr, s.lport);
                *conns.entry(nm).or_insert(0) += 1;
            }

            // Prozess-Caches auf lebende PIDs klemmen
            self.comm.retain(|k, _| live_pids.contains(k));
        }

        // Prozess-Summe darf die Host-Rate nicht übersteigen (proportional)
        if !raw.is_empty() {
            let prx: f64 = raw.values().map(|e| e.rx).sum();
            let ptx: f64 = raw.values().map(|e| e.tx).sum();
            if prx > tot_rx && tot_rx > 0.0 {
                let sc = tot_rx / prx;
                for e in raw.values_mut() {
                    e.rx *= sc;
                }
            }
            if ptx > tot_tx && tot_tx > 0.0 {
                let sc = tot_tx / ptx;
                for e in raw.values_mut() {
                    e.tx *= sc;
                }
            }
        }

        // --- EMA + Aktivitäts-Decay ----------------------------------------
        for (name, e) in raw.iter() {
            let merged = match self.ema.get(name) {
                Some(old) => Rate {
                    rx: EMA * e.rx + (1.0 - EMA) * old.rx,
                    tx: EMA * e.tx + (1.0 - EMA) * old.tx,
                },
                None => *e,
            };
            self.ema.insert(name.clone(), merged);
            self.active.insert(name.clone(), mono);
        }

        let mut emitted: HashMap<String, Rate> = HashMap::new();
        for (name, ema) in self.ema.iter() {
            let last = *self.active.get(name).unwrap_or(&0.0);
            if mono - last >= DECAY_S {
                continue;
            }
            let mut v = *ema;
            if !raw.contains_key(name) {
                v.rx *= 1.0 - EMA;
                v.tx *= 1.0 - EMA;
            }
            if link_cap > 0.0 {
                v.rx = v.rx.min(link_cap);
                v.tx = v.tx.min(link_cap);
            }
            emitted.insert(name.clone(), v);
        }
        self.ema.retain(|k, _| emitted.contains_key(k));
        self.active.retain(|k, _| emitted.contains_key(k));

        let mut procs: Vec<Value> = emitted
            .iter()
            .map(|(n, v)| {
                json!({
                    "name": n,
                    "rx": round1(v.rx),
                    "tx": round1(v.tx),
                    "container": Value::Null,
                    "conns": conns.get(n).copied().unwrap_or(0),
                })
            })
            .collect();
        sort_by_sum(&mut procs, "rx", "tx");

        // --- Rest (Kernel/UDP/ungenau) -------------------------------------
        let proc_rx: f64 = procs.iter().map(|p| p["rx"].as_f64().unwrap_or(0.0)).sum();
        let proc_tx: f64 = procs.iter().map(|p| p["tx"].as_f64().unwrap_or(0.0)).sum();
        let rest_raw = Rate {
            rx: (tot_rx - proc_rx).max(0.0),
            tx: (tot_tx - proc_tx).max(0.0),
        };
        self.ema_rest = Some(match self.ema_rest {
            None => rest_raw,
            Some(old) => Rate {
                rx: EMA * rest_raw.rx + (1.0 - EMA) * old.rx,
                tx: EMA * rest_raw.tx + (1.0 - EMA) * old.tx,
            },
        });
        let rest = self.ema_rest.unwrap_or_default();

        // --- Interfaces (sortiert nach Last) -------------------------------
        let mut iface_list: Vec<(String, f64, f64, bool)> = iface_rates
            .iter()
            .map(|(n, (r, t, up))| (n.clone(), *r, *t, *up))
            .collect();
        iface_list.sort_by(|a, b| {
            (b.1 + b.2)
                .partial_cmp(&(a.1 + a.2))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let interfaces: Vec<Value> = iface_list
            .iter()
            .map(|(n, r, t, up)| {
                json!({
                    "name": n,
                    "rx": round1(*r),
                    "tx": round1(*t),
                    "uplink": up,
                    "container": Value::Null,
                })
            })
            .collect();

        // --- Disk-I/O und CPU/RAM pro Prozess ------------------------------
        let disk = self.disk_tick(mono, dt);
        let system = self.sys_tick(mono, dt);
        let storage = self.storage_snapshot(mono);

        let cpu = system["cpu"].as_f64().unwrap_or(0.0);
        let mem_used = system["mem_used"].as_u64().unwrap_or(0);
        let mem_total = system["mem_total"].as_u64().unwrap_or(0);
        let pid1 = pid1_comm();
        let pcount = proc_count();
        self.ss_ok = ss_ok;

        let payload = json!({
            "version": self.version,
            "hostname": self.hostname,
            "ts": now_secs(),
            "totals": {"rx": round1(tot_rx), "tx": round1(tot_tx)},
            "rest": {"rx": round1(rest.rx.min(tot_rx)), "tx": round1(rest.tx.min(tot_tx))},
            "interfaces": interfaces,
            "processes": procs,
            "containers": Vec::<Value>::new(),
            "disk": disk,
            "system": system,
            "storage": storage,
            "storage_host": self.storage_host,
            "ss_error": self.ss_error.clone(),
            "ss_ok": ss_ok,
            "pid1": pid1,
            "proc_count": pcount,
            "docker": {"socket": docker_socket().is_some(), "containers": 0,
                       "macs": 0, "fdb": 0, "veths_mapped": 0},
        });

        Snapshot {
            payload,
            cpu,
            mem_used,
            mem_total,
            rx: tot_rx,
            tx: tot_tx,
            processes: emitted.len(),
            ss_ok,
            ss_error: self.ss_error.clone(),
        }
    }

    /// Prozessname für Anzeige/Zuordnung: /proc/comm, smbd-Sonderfall mit
    /// vollständiger Client-IP.
    fn display_name(&mut self, pid: u32, raddr: &str, lport: u16) -> String {
        let base = self.comm_for(pid);
        if (base == "smbd" || base.starts_with("smbd[")) && !raddr.is_empty() {
            return format!("smbd[{raddr}]");
        }
        // docker-proxy hat keine sprechende comm-Zeile: der lokale Port sagt,
        // welcher Container gemeint ist (gleiche Namen wie im Agenten).
        if base == "docker-proxy" && lport > 0 {
            return format!("docker-proxy:{lport}");
        }
        base
    }

    // ----------------------------------------------------------------------
    // ss
    // ----------------------------------------------------------------------
    fn run_ss(&mut self) -> Option<HashMap<u64, Sock>> {
        match run_timeout("ss", &["-tinpe"], 3) {
            Ok(o) if o.status_success => {
                self.ss_error = None;
                Some(parse_ss(&o.stdout))
            }
            Ok(o) => {
                let msg = if o.stderr.trim().is_empty() {
                    format!("ss exit {}", o.code)
                } else {
                    o.stderr.trim().to_string()
                };
                self.ss_error = Some(msg);
                None
            }
            Err(e) => {
                self.ss_error = Some(e);
                None
            }
        }
    }

    // ----------------------------------------------------------------------
    // Namen, Routen, Uplink
    // ----------------------------------------------------------------------
    fn comm_for(&mut self, pid: u32) -> String {
        if let Some(n) = self.comm.get(&pid) {
            return n.clone();
        }
        let mut name: String = fs::read_to_string(format!("{PROC}/{pid}/comm"))
            .map(|s| s.trim().chars().take(40).collect())
            .unwrap_or_default();
        if name.is_empty() {
            name = format!("pid{pid}");
        }
        // /proc/<pid>/comm ist auf 15 Zeichen begrenzt: "smbd[192.168.2." —
        // die volle Client-IP kennt nur der Socket des Prozesses.
        if name.starts_with("smbd[") && !name.contains(']') {
            for s in self.prev_ss.values() {
                if s.pid == pid && !s.raddr.is_empty() {
                    let full = format!("smbd[{}]", s.raddr);
                    self.comm.insert(pid, full.clone());
                    return full;
                }
            }
            return name;
        }
        self.comm.insert(pid, name.clone());
        name
    }

    fn default_route_ifaces(&mut self) -> Vec<String> {
        let now = self.mono();
        if let Some(ts) = self.routes_ts {
            if now - ts < ROUTE_TTL_S {
                return self.routes.clone();
            }
        }
        let mut set: Vec<String> = Vec::new();
        if let Ok(text) = fs::read_to_string(format!("{PROC}/net/route")) {
            for line in text.lines().skip(1) {
                let p: Vec<&str> = line.split_whitespace().collect();
                // Destination 00000000 und Flags UP|GATEWAY (0x3) = Default-Route
                if p.len() >= 4 && p[1] == "00000000" {
                    let flags = u32::from_str_radix(p[3], 16).unwrap_or(0);
                    if flags & 0x3 == 0x3 && !set.iter().any(|x| x == p[0]) {
                        set.push(p[0].to_string());
                    }
                }
            }
        }
        self.routes = set.clone();
        self.routes_ts = Some(now);
        set
    }

    fn is_uplink(&mut self, name: &str, ifaces: &HashMap<String, (u64, u64)>) -> bool {
        if !self.uplink_cfg.is_empty() {
            return self
                .uplink_cfg
                .iter()
                .any(|u| name == u || name.starts_with(u.as_str()));
        }
        let routes = self.default_route_ifaces();
        if !routes.is_empty() {
            return routes.iter().any(|r| r == name);
        }
        if ifaces.contains_key("br0") {
            return name == "br0";
        }
        if ifaces.contains_key("bond0") {
            return name == "bond0";
        }
        ["eth", "enp", "ens", "eno", "wlan", "wlp", "wlo"]
            .iter()
            .any(|p| name.starts_with(p))
    }

    // ----------------------------------------------------------------------
    // Disk-I/O pro Prozess (/proc/<pid>/io)
    // ----------------------------------------------------------------------
    fn disk_read(&self) -> HashMap<u32, (u64, u64)> {
        let mut out = HashMap::new();
        let dir = match fs::read_dir(PROC) {
            Ok(d) => d,
            Err(_) => return out,
        };
        for e in dir.flatten() {
            let fname = e.file_name();
            let pid: u32 = match fname.to_string_lossy().parse() {
                Ok(p) => p,
                Err(_) => continue,
            };
            let text = match fs::read_to_string(format!("{PROC}/{pid}/io")) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let mut r = 0u64;
            let mut w = 0u64;
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("read_bytes:") {
                    r = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = line.strip_prefix("write_bytes:") {
                    w = v.trim().parse().unwrap_or(0);
                }
            }
            out.insert(pid, (r, w));
        }
        out
    }

    fn disk_tick(&mut self, mono: f64, dt: f64) -> Vec<Value> {
        let disk_now = self.disk_read();
        let mut disk_raw: HashMap<String, Rate> = HashMap::new();
        if !self.disk_prev.is_empty() && dt > 0.0 {
            for (pid, (r, w)) in disk_now.iter() {
                let prev = match self.disk_prev.get(pid) {
                    Some(p) => *p,
                    None => continue,
                };
                let dr = ((*r as f64 - prev.0 as f64) / dt).max(0.0);
                let dw = ((*w as f64 - prev.1 as f64) / dt).max(0.0);
                if dr <= 0.0 && dw <= 0.0 {
                    continue;
                }
                let name = self.comm_for(*pid);
                let e = disk_raw.entry(name.clone()).or_insert(Rate::default());
                e.rx += dr;
                e.tx += dw;
                let ring = self
                    .disk_ring
                    .entry(name)
                    .or_insert_with(|| VecDeque::with_capacity(RING));
                if ring.len() == RING {
                    ring.pop_front();
                }
                ring.push_back((dr, dw));
            }
        }
        for (name, ring) in self.disk_ring.iter_mut() {
            if !disk_raw.contains_key(name) {
                if ring.len() == RING {
                    ring.pop_front();
                }
                ring.push_back((0.0, 0.0));
            }
        }
        self.disk_prev = disk_now;

        for (name, e) in disk_raw.iter() {
            let merged = match self.disk_ema.get(name) {
                Some(old) => Rate {
                    rx: EMA * e.rx + (1.0 - EMA) * old.rx,
                    tx: EMA * e.tx + (1.0 - EMA) * old.tx,
                },
                None => *e,
            };
            self.disk_ema.insert(name.clone(), merged);
            self.disk_active.insert(name.clone(), mono);
        }

        let mut emitted: HashMap<String, (Rate, f64, f64)> = HashMap::new();
        for (name, ema) in self.disk_ema.iter() {
            let last = *self.disk_active.get(name).unwrap_or(&0.0);
            if mono - last >= DECAY_S {
                continue;
            }
            let mut v = *ema;
            if !disk_raw.contains_key(name) {
                v.rx *= 1.0 - EMA;
                v.tx *= 1.0 - EMA;
            }
            let (r10, w10) = match self.disk_ring.get(name) {
                Some(ring) if !ring.is_empty() => {
                    let n = ring.len() as f64;
                    (
                        ring.iter().map(|x| x.0).sum::<f64>() / n,
                        ring.iter().map(|x| x.1).sum::<f64>() / n,
                    )
                }
                _ => (0.0, 0.0),
            };
            emitted.insert(name.clone(), (v, r10, w10));
        }
        self.disk_ema.retain(|k, _| emitted.contains_key(k));
        self.disk_active.retain(|k, _| emitted.contains_key(k));
        self.disk_ring.retain(|k, _| emitted.contains_key(k));

        let mut out: Vec<Value> = emitted
            .iter()
            .filter(|(_, (v, _, _))| v.rx + v.tx > 0.5)
            .map(|(n, (v, r10, w10))| {
                json!({
                    "name": n,
                    "read": round1(v.rx),
                    "write": round1(v.tx),
                    "read10": round1(*r10),
                    "write10": round1(*w10),
                    "container": Value::Null,
                })
            })
            .collect();
        sort_by_sum(&mut out, "read", "write");
        out
    }

    // ----------------------------------------------------------------------
    // CPU/RAM pro Prozess
    // ----------------------------------------------------------------------
    fn sys_tick(&mut self, mono: f64, dt: f64) -> Value {
        // Host-CPU aus /proc/stat
        let mut cpu_total = 0.0;
        let mut cpu_idle = 0.0;
        if let Ok(text) = fs::read_to_string(format!("{PROC}/stat")) {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("cpu ") {
                    let vals: Vec<f64> = rest
                        .split_whitespace()
                        .map(|x| x.parse().unwrap_or(0.0))
                        .collect();
                    cpu_total = vals.iter().sum();
                    if vals.len() > 4 {
                        cpu_idle = vals[3] + vals[4];
                    }
                    break;
                }
            }
            if self.ncpu <= 1.0 {
                let n = text
                    .lines()
                    .filter(|l| {
                        l.starts_with("cpu")
                            && l.chars()
                                .nth(3)
                                .map(|c| c.is_ascii_digit())
                                .unwrap_or(false)
                    })
                    .count() as f64;
                self.ncpu = if n > 0.0 { n } else { 1.0 };
            }
        }

        let mut t_d = 0.0;
        let mut cpu_pct = 0.0;
        if let Some(prev) = self.cpu_tot_prev {
            if dt > 0.0 && cpu_total > prev.0 {
                t_d = cpu_total - prev.0;
                let i_d = (cpu_total - cpu_idle) - (prev.0 - prev.1);
                if t_d > 0.0 {
                    cpu_pct = ((i_d / t_d) * 100.0).max(0.0);
                }
            }
        }
        self.cpu_tot_prev = Some((cpu_total, cpu_idle));

        let (mem_total, mem_avail) = read_meminfo();

        // Pro Prozess: CPU-Differenz + VmRSS
        let mut sys_raw: HashMap<u32, (f64, f64, u64)> = HashMap::new();
        let mut now_pids: Vec<u32> = Vec::new();
        if let Ok(dir) = fs::read_dir(PROC) {
            for e in dir.flatten() {
                let fname = e.file_name();
                let pid: u32 = match fname.to_string_lossy().parse() {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                now_pids.push(pid);
                let st = match fs::read_to_string(format!("{PROC}/{pid}/stat")) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let rp = match st.rfind(')') {
                    Some(i) => i,
                    None => continue,
                };
                let parts: Vec<&str> = st[rp + 1..].split_whitespace().collect();
                if parts.len() < 13 {
                    continue;
                }
                let utime: f64 = parts[11].parse().unwrap_or(0.0);
                let stime: f64 = parts[12].parse().unwrap_or(0.0);

                let mut mem = 0u64;
                if let Ok(status) = fs::read_to_string(format!("{PROC}/{pid}/status")) {
                    for line in status.lines() {
                        if let Some(v) = line.strip_prefix("VmRSS:") {
                            mem = v
                                .split_whitespace()
                                .next()
                                .and_then(|x| x.parse::<u64>().ok())
                                .unwrap_or(0)
                                * 1024;
                            break;
                        }
                    }
                }

                let total_proc = utime + stime;
                let mut cpu_raw = 0.0;
                if let Some(prev) = self.cpu_prev.get(&pid) {
                    let d_proc = total_proc - prev;
                    if d_proc > 0.0 && t_d > 0.0 {
                        cpu_raw = ((d_proc / t_d) * 100.0).max(0.0);
                    }
                }
                self.cpu_prev.insert(pid, total_proc);

                let ring = self
                    .sys_ring
                    .entry(pid)
                    .or_insert_with(|| VecDeque::with_capacity(RING));
                if ring.len() == RING {
                    ring.pop_front();
                }
                ring.push_back(cpu_raw);
                let cpu10 = if ring.is_empty() {
                    0.0
                } else {
                    ring.iter().sum::<f64>() / ring.len() as f64
                };
                if cpu_raw > 0.3 || cpu10 > 0.3 || mem > 5 * 1024 * 1024 {
                    sys_raw.insert(pid, (cpu_raw, cpu10, mem));
                }
            }
        }
        self.cpu_prev.retain(|k, _| now_pids.contains(k));
        self.sys_ring.retain(|k, _| now_pids.contains(k));

        // EMA je PID, dann Summe je Name (mehrere PIDs zählen zusammen)
        let mut emitted: HashMap<String, (f64, f64, u64)> = HashMap::new();
        for (pid, (cpu_raw, cpu10, mem)) in sys_raw.iter() {
            let name = self.comm_for(*pid);
            let shaped = match self.sys_ema.get(pid) {
                Some(old) => EMA * cpu_raw + (1.0 - EMA) * old,
                None => *cpu_raw,
            };
            self.sys_ema.insert(*pid, shaped);
            self.sys_active.insert(*pid, mono);
            let e = emitted.entry(name).or_insert((0.0, 0.0, 0));
            // Anteil an EINEM Kern (wie top/htop), kann >100 % werden
            e.0 += shaped * self.ncpu;
            e.1 += cpu10 * self.ncpu;
            e.2 += *mem;
        }
        let expired: Vec<u32> = self
            .sys_ema
            .keys()
            .filter(|pid| mono - self.sys_active.get(pid).copied().unwrap_or(0.0) >= DECAY_S)
            .copied()
            .collect();
        for pid in expired {
            self.sys_ema.remove(&pid);
            self.sys_active.remove(&pid);
        }

        let mut procs: Vec<Value> = emitted
            .iter()
            .map(|(n, (c, c10, m))| {
                json!({
                    "name": n,
                    "cpu": round1(*c),
                    "cpu10": round1(*c10),
                    "mem": m,
                    "container": Value::Null,
                })
            })
            .collect();
        procs.sort_by(|a, b| {
            b["cpu"]
                .as_f64()
                .unwrap_or(0.0)
                .partial_cmp(&a["cpu"].as_f64().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if self.host_ring.len() == RING {
            self.host_ring.pop_front();
        }
        self.host_ring.push_back(cpu_pct);
        let host_cpu10 = if self.host_ring.is_empty() {
            0.0
        } else {
            self.host_ring.iter().sum::<f64>() / self.host_ring.len() as f64
        };

        json!({
            "cpu": round1(cpu_pct),
            "cpu10": round1(host_cpu10),
            "mem_total": mem_total,
            "mem_used": mem_total.saturating_sub(mem_avail),
            "procs": procs,
        })
    }

    // ----------------------------------------------------------------------
    // Füllstände / Mount-Hierarchie (60-s-Cache)
    // ----------------------------------------------------------------------
    fn storage_snapshot(&mut self, mono: f64) -> Vec<Value> {
        if let Some(ts) = self.storage_ts {
            if mono - ts < STORAGE_TTL_S {
                return self.storage.clone();
            }
        }
        let mut out: Vec<Value> = Vec::new();

        // Läuft der Prozess auf dem Host? (/proc/1/root == /)
        self.storage_host = match (dev_of("/proc/1/root/"), dev_of("/")) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };

        if let Ok(text) = fs::read_to_string("/proc/1/mounts") {
            let mut mounts: Vec<(String, String, String)> = Vec::new();
            let mut seen: Vec<String> = Vec::new();
            for line in text.lines() {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() < 3 {
                    continue;
                }
                if SKIP_FS.contains(&f[2]) || seen.iter().any(|p| p == f[1]) {
                    continue;
                }
                seen.push(f[1].to_string());
                mounts.push((f[0].to_string(), f[1].to_string(), f[2].to_string()));
            }
            let paths: Vec<String> = mounts.iter().map(|m| m.1.clone()).collect();
            let mut parent_of: HashMap<String, Option<String>> = HashMap::new();
            for m in mounts.iter() {
                let p = &m.1;
                let mut best: Option<String> = None;
                for q in paths.iter() {
                    if q == p {
                        continue;
                    }
                    let prefix = format!("{}/", q.trim_end_matches('/'));
                    if p.starts_with(&prefix)
                        && best.as_ref().map(|b| q.len() > b.len()).unwrap_or(true)
                    {
                        best = Some(q.clone());
                    }
                }
                parent_of.insert(p.clone(), best);
            }
            let mut level_of: HashMap<String, u32> = HashMap::new();
            for m in mounts.iter() {
                let mut lv = 0u32;
                let mut pp = parent_of.get(&m.1).cloned().flatten();
                while let Some(p) = pp {
                    lv += 1;
                    pp = parent_of.get(&p).cloned().flatten();
                }
                level_of.insert(m.1.clone(), lv);
            }
            for (dev, path, fstype) in mounts.iter() {
                let dev_u = unescape(dev);
                let path_u = unescape(path);
                // Im Container zeigt /proc/1/root auf das Host-Root (pid:host);
                // auf dem Desktop selbst ist /proc/1/root nicht lesbar -> dann
                // direkt den Pfad messen.
                let (size, used, free) = match statvfs(&format!("/proc/1/root{path_u}"))
                    .or_else(|| statvfs(&path_u))
                {
                    Some(v) => v,
                    None => continue,
                };
                out.push(json!({
                    "name": if fstype == "zfs" { dev_u.clone() } else { path_u.clone() },
                    "path": path_u,
                    "size": size,
                    "used": used,
                    "free": free,
                    "type": fstype,
                    "parent": parent_of.get(path).cloned().flatten(),
                    "level": level_of.get(path).copied().unwrap_or(0),
                }));
            }
        }
        self.storage = out.clone();
        self.storage_ts = Some(mono);
        out
    }
}

// --------------------------------------------------------------------------
// Helfer
// --------------------------------------------------------------------------

struct CmdOut {
    stdout: String,
    stderr: String,
    code: i32,
    status_success: bool,
}

/// Reads a pipe on its own thread and forwards every chunk it gets. Nothing here
/// waits for end-of-stream, so a pipe held open by a grandchild cannot stall the
/// caller -- it only means the channel goes quiet.
fn drain_pipe<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut pipe = match pipe {
            Some(p) => p,
            None => return,
        };
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

/// Takes chunks until the channel stays quiet for `grace`, so a caller that has
/// already seen the child exit still gets the output that was written so far.
fn collect_chunks(rx: &std::sync::mpsc::Receiver<Vec<u8>>, grace: Duration) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        match rx.recv_timeout(grace) {
            Ok(chunk) => out.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    out
}

/// Run a command with a hard timeout (std has none). Kills it on expiry.
///
/// The pipes must be drained **while** the child runs: `ss -tinpe` emits >64 KiB
/// once a few dozen sockets are open, which is more than one pipe buffer, so a
/// child whose stdout is only read after `wait()` blocks on write and hits the
/// deadline instead of finishing. Two reader threads keep the buffers empty;
/// `try_wait()` then only measures the child's real runtime.
fn run_timeout(cmd: &str, args: &[&str], secs: u64) -> Result<CmdOut, String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("{cmd} not installed (iproute2?)")
            } else {
                format!("{cmd}: {e}")
            }
        })?;

    // Reader threads drain both pipes while the child runs (see the doc comment)
    // and hand over *chunks*, not one buffer at the end: if a grandchild keeps the
    // pipe open, `read_to_end` never returns, and both a `join()` and a single
    // end-of-stream message would lose everything that already arrived.
    let out_rx = drain_pipe(child.stdout.take());
    let err_rx = drain_pipe(child.stderr.take());

    let deadline = Instant::now() + Duration::from_secs(secs);
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("{cmd}: {e}")),
        }
    };

    let status = child.wait().map_err(|e| e.to_string())?;
    let grace = Duration::from_millis(500);
    let stdout = collect_chunks(&out_rx, grace);
    let stderr = collect_chunks(&err_rx, grace);
    if timed_out {
        return Err(format!("{cmd} timed out after {secs}s"));
    }
    Ok(CmdOut {
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
        code: status.code().unwrap_or(-1),
        status_success: status.success(),
    })
}

/// `ss -tinpe` -> {inode: Sock}. Cumulative counters per socket inode, so a
/// socket that moves between PIDs (smbd fork) keeps one continuous rate.
/// rx = bytes_received, tx = bytes_acked (vom Peer bestätigt = wirklich raus).
fn parse_ss(text: &str) -> HashMap<u64, Sock> {
    let mut res: HashMap<u64, Sock> = HashMap::new();
    let mut cur: Option<u64> = None;
    for line in text.lines() {
        if !line.is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
            // Neuer Socket-Block. Sockets ohne users:-Angabe (fremder
            // PID-Namespace oder fehlende Rechte) haben keinen Prozessbezug ->
            // cur zurücksetzen, sonst würden ihre Zähler dem VORHERIGEN Socket
            // zugeschlagen und dessen Rate springt auf Terabyte-Werte.
            let pid = match parse_users(line) {
                Some(p) => p,
                None => {
                    cur = None;
                    continue;
                }
            };
            let ino = match parse_ino(line) {
                Some(i) => i,
                None => {
                    cur = None;
                    continue;
                }
            };
            cur = Some(ino);
            res.entry(ino).or_insert(Sock {
                pid,
                rx: 0.0,
                tx: 0.0,
                lport: local_port(line),
                raddr: remote_addr(line),
                estab: line.starts_with("ESTAB"),
            });
            continue;
        }
        let ino = match cur {
            Some(i) => i,
            None => continue,
        };
        if let Some(s) = res.get_mut(&ino) {
            if let Some(v) = field_value(line, "bytes_acked:") {
                s.tx = v;
            }
            if let Some(v) = field_value(line, "bytes_received:") {
                s.rx = v;
            }
        }
    }
    res
}

/// `users:(("name",pid=1234,fd=5))` -> pid
fn parse_users(line: &str) -> Option<u32> {
    let i = line.find("users:((")?;
    let rest = &line[i + 8..];
    let p = rest.find(",pid=")?;
    let after = &rest[p + 5..];
    let end = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    after[..end].parse().ok()
}

fn parse_ino(line: &str) -> Option<u64> {
    let i = line.find("ino:")?;
    let after = &line[i + 4..];
    let end = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    after[..end].parse().ok()
}

/// Lokaler Port = 4. Feld, letzter ':'-Teil ("10.0.0.1:6379", "[::1]:6379")
fn local_port(line: &str) -> u16 {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 4 {
        return 0;
    }
    parts[3]
        .rsplit(':')
        .next()
        .unwrap_or("")
        .trim_end_matches(']')
        .parse()
        .unwrap_or(0)
}

/// Remote-IP ohne Port (5. Feld), "" bei Wildcard
fn remote_addr(line: &str) -> String {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 5 || parts[4] == "0.0.0.0:*" {
        return String::new();
    }
    let a = parts[4];
    let mut it = a.rsplitn(2, ':');
    let _port = it.next();
    it.next()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string()
}

fn field_value(line: &str, key: &str) -> Option<f64> {
    let i = line.find(key)?;
    let after = &line[i + key.len()..];
    let end = after
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after.len());
    after[..end].parse().ok()
}

fn read_net_dev() -> HashMap<String, (u64, u64)> {
    let mut dev = HashMap::new();
    if let Ok(text) = fs::read_to_string(format!("{PROC}/net/dev")) {
        for line in text.lines().skip(2) {
            let (iface, rest) = match line.split_once(':') {
                Some(v) => v,
                None => continue,
            };
            let f: Vec<&str> = rest.split_whitespace().collect();
            if f.len() < 9 {
                continue;
            }
            let rx = f[0].parse::<u64>().unwrap_or(0);
            let tx = f[8].parse::<u64>().unwrap_or(0);
            dev.insert(iface.trim().to_string(), (rx, tx));
        }
    }
    dev
}

fn read_meminfo() -> (u64, u64) {
    let mut total = 0u64;
    let mut avail = 0u64;
    if let Ok(text) = fs::read_to_string(format!("{PROC}/meminfo")) {
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("MemTotal:") {
                total = v
                    .split_whitespace()
                    .next()
                    .and_then(|x| x.parse::<u64>().ok())
                    .unwrap_or(0)
                    * 1024;
            } else if let Some(v) = line.strip_prefix("MemAvailable:") {
                avail = v
                    .split_whitespace()
                    .next()
                    .and_then(|x| x.parse::<u64>().ok())
                    .unwrap_or(0)
                    * 1024;
            }
        }
    }
    (total, avail)
}

fn pid1_comm() -> String {
    fs::read_to_string(format!("{PROC}/1/comm"))
        .map(|s| s.trim().chars().take(40).collect())
        .unwrap_or_else(|_| "?".to_string())
}

fn proc_count() -> usize {
    match fs::read_dir(PROC) {
        Ok(d) => d
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().parse::<u32>().is_ok())
            .count(),
        Err(_) => 0,
    }
}

fn dev_of(path: &str) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| m.dev())
}

fn sort_by_sum(rows: &mut [Value], a: &str, b: &str) {
    rows.sort_by(|x, y| {
        let sx = x[a].as_f64().unwrap_or(0.0) + x[b].as_f64().unwrap_or(0.0);
        let sy = y[a].as_f64().unwrap_or(0.0) + y[b].as_f64().unwrap_or(0.0);
        sy.partial_cmp(&sx).unwrap_or(std::cmp::Ordering::Equal)
    });
}

/// `/proc/mounts` escapes spaces, tabs, newlines and backslashes as octal.
fn unescape(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// (size, used, free) in bytes
fn statvfs(path: &str) -> Option<(u64, u64, u64)> {
    let c = CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 {
        st.f_frsize
    } else {
        st.f_bsize
    } as u64;
    if frsize == 0 || st.f_blocks == 0 {
        return None;
    }
    let size = frsize * st.f_blocks;
    let used = size.saturating_sub(frsize * st.f_bavail as u64);
    Some((size, used, size - used))
}

pub fn docker_socket() -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    for cand in ["/var/run/docker.sock", "/run/docker.sock"] {
        if let Ok(md) = fs::metadata(cand) {
            if md.file_type().is_socket() {
                return Some(cand.to_string());
            }
        }
    }
    None
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ss_users_and_counters() {
        // Format wie `ss -tinpe`: Socket-Zeile, danach eingerueckte Details
        let sample = concat!(
            "State  Recv-Q Send-Q Local Address:Port  Peer Address:Port Process\n",
            "ESTAB  0      0          10.0.0.2:22       10.0.0.5:50321 ",
            "users:((\"sshd\",pid=42,fd=4)) uid:1000 ino:12345\n",
            "\t cubic wscale:7,7 bytes_acked:9000 bytes_received:5000\n",
            "ESTAB  0      0          10.0.0.2:443      10.0.0.9:41111\n",
            "\t cubic bytes_acked:20 bytes_received:30\n",
        );
        let res = parse_ss(sample);
        assert_eq!(res.len(), 1, "socket without users: must be dropped");
        let s = res.get(&12345).expect("inode 12345 missing");
        assert_eq!(s.pid, 42);
        assert_eq!(s.rx, 5000.0);
        assert_eq!(s.tx, 9000.0);
        assert_eq!(s.lport, 22);
        assert_eq!(s.raddr, "10.0.0.5");
        assert!(s.estab);
    }

    #[test]
    fn parses_users_field() {
        assert_eq!(
            parse_users("ESTAB 0 0 1.2.3.4:22 5.6.7.8:5 users:((\"sshd\",pid=42,fd=4))"),
            Some(42)
        );
        assert_eq!(parse_users("ESTAB 0 0 1.2.3.4:22 5.6.7.8:5"), None);
    }

    #[test]
    fn reads_own_host() {
        let mut c = Collector::new("test", "localhost", Vec::new());
        let s1 = c.tick();
        assert!(s1.mem_total > 0, "meminfo must parse");
        assert!(
            s1.payload["proc_count"].as_u64().unwrap_or(0) > 0,
            "processes must be counted"
        );
        std::thread::sleep(Duration::from_millis(400));
        let s2 = c.tick();
        assert!(s2.cpu >= 0.0 && s2.cpu <= 100.0);
        assert!(s2.payload["interfaces"].is_array());
        assert!(s2.payload["system"]["procs"].is_array());
    }

    #[test]
    fn unescapes_mount_paths() {
        assert_eq!(unescape("Docker\\040SSD"), "Docker SSD");
        assert_eq!(unescape("/plain"), "/plain");
    }

    /// Regression: a child that writes more than one pipe buffer (64 KiB) used to
    /// block forever because stdout was only read after `wait()`, so every
    /// `ss -tinpe` run with a few dozen sockets "timed out" and the tray fell to
    /// Warn — invisible in Cinnamon. 70 000 bytes is just past the buffer edge.
    #[test]
    fn run_timeout_drains_more_than_one_pipe_buffer() {
        let started = Instant::now();
        let out = run_timeout("sh", &["-c", "head -c 70000 /dev/zero"], 3)
            .expect("70000 bytes must not time out");
        assert_eq!(out.stdout.len(), 70000);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "must finish long before the deadline, took {:?}",
            started.elapsed()
        );
    }

    /// The exact size seen on the Mint (`ss -tinpe` with 71 sockets).
    #[test]
    fn run_timeout_handles_the_observed_ss_size() {
        let out = run_timeout("sh", &["-c", "head -c 83436 /dev/zero"], 3)
            .expect("83436 bytes must not time out");
        assert_eq!(out.stdout.len(), 83436);
    }

    /// A grandchild that inherits stdout keeps the pipe open after the direct
    /// child exits. The function must still return promptly -- a `join()` on the
    /// reader thread would wait for the grandchild (here 30 s), which is the same
    /// "hang instead of deadline" failure in a different disguise.
    #[test]
    fn run_timeout_returns_when_a_grandchild_holds_the_pipe() {
        let started = Instant::now();
        let out = run_timeout("sh", &["-c", "sleep 30 & echo done"], 3);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "took {took:?}");
        let out = out.expect("the direct child exited, so this is not a timeout");
        assert!(out.stdout.contains("done"), "stdout: {:?}", out.stdout);
    }
}
