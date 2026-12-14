//! NetSpy desktop agent (tray).
//!
//! Lives in the system tray and pushes this desktop's metrics to a NetSpy
//! dashboard. It never opens a port: the dashboard is the only direction, so
//! nothing has to be allowed through a firewall.
//!
//! It sends the full set, exactly like the Linux agent on a server: interfaces,
//! per-process network (socket counters via `ss -tinpe`), per-process CPU/RAM,
//! per-process disk I/O, fill levels and the whole process table.
//!
//!   netspy-tray              start the tray (stays in the tray, no window)
//!   netspy-tray --check      print the permission checks and exit
//!   netspy-tray --once       print the payload that would be pushed
//!   netspy-tray --push       push once and print what the dashboard said
//!   netspy-tray --config     print the config path and its content
//!   netspy-tray --help

mod checks;
mod collect;
mod config;
mod desktop;
mod push;
mod tray;

use crate::config::Config;
use ksni::Handle;
use serde_json::Value;
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = args.first().map(|s| s.as_str()).unwrap_or("");

    match flag {
        "--help" | "-h" => return help(),
        "--version" | "-V" => return println!("netspy-tray {VERSION}"),
        "--check" => cmd_check(),
        "--once" => cmd_once(),
        "--push" => cmd_push(),
        "--config" => cmd_config(),
        "--autostart" => cmd_autostart(&args[1..]),
        "" => {}
        other => {
            eprintln!("unknown option: {other}\n");
            help();
            std::process::exit(2);
        }
    }

    // --- Tray-Modus ------------------------------------------------------
    let (cfg, notes) = Config::load();
    for n in &notes {
        eprintln!("[netspy] config: {n}");
    }
    let bin = current_exe_string();
    let initial = checks::run_all(&cfg.token, &bin);

    println!("[netspy] NetSpy tray {VERSION} - agent for {bin}");
    println!("[netspy] dashboard : {}", cfg.dashboard);
    println!("[netspy] hostname  : {}", cfg.hostname);
    println!(
        "[netspy] push      : every {} s, token {}",
        cfg.interval_sec,
        if cfg.token.trim().is_empty() {
            "MISSING - the dashboard will answer 401"
        } else {
            "set"
        }
    );
    println!("[netspy] config    : {}", cfg.path.display());
    println!("[netspy] data      : interfaces, per-process network (ss -tinpe), CPU/RAM, disk I/O, storage");
    for c in &initial {
        println!("[netspy] check     : {} {}", state_mark(c.state), c.label);
    }

    let Some(_lock) = desktop::single_instance() else {
        println!("[netspy] already running - this second instance exits");
        desktop::notify("NetSpy", "The tray is already running");
        return;
    };

    let tray = tray::NetSpyTray::new(&cfg, initial);
    let push_now = tray.push_now.clone();
    let service = ksni::TrayService::new(tray);
    let handle = service.handle();
    {
        let handle = handle.clone();
        let cfg = cfg.clone();
        std::thread::spawn(move || worker(handle, cfg, push_now));
    }
    if let Err(e) = service.run() {
        eprintln!("[netspy] tray: {e}");
        eprintln!("[netspy] tip: the tray needs a running desktop session (D-Bus StatusNotifierItem)");
        std::process::exit(1);
    }
}

fn state_mark(s: &str) -> &'static str {
    match s {
        "ok" => "✔",
        "limited" => "◐",
        _ => "✖",
    }
}

/// Samples, checks and pushes until the process ends.
fn worker(
    handle: Handle<tray::NetSpyTray>,
    cfg: Config,
    push_now: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let mut collector = collect::Collector::new(VERSION, &cfg.hostname, cfg.uplink_list());
    let bin = current_exe_string();
    let mut last_checks = 0.0f64;
    let mut check_list = checks::run_all(&cfg.token, &bin);
    let mut probed = 0.0f64;
    let mut pushes = 0u64;
    let mut fails = 0u64;

    loop {
        let snap = collector.tick();

        // Rechte alle 15 s neu bewerten (setcap wirkt erst nach Neustart, aber
        // eine geaenderte Config soll sofort sichtbar werden).
        if collect::now_secs() - last_checks > 15.0 {
            check_list = checks::run_all(&cfg.token, &bin);
            last_checks = collect::now_secs();
        }

        let mut payload = snap.payload.clone();
        payload["permissions"] = Value::Array(check_list.iter().map(|c| c.to_json()).collect());
        payload["client"] = Value::String(format!("netspy-tray {VERSION}"));
        payload["push"] = Value::Bool(true);

        let result = push::push(&cfg, &payload);

        // Dashboard-Version gelegentlich abfragen - sie erklaert in der UI, ob
        // Server und Client zusammenpassen.
        let mut dash_version = String::new();
        if result.ok && collect::now_secs() - probed > 60.0 {
            if let Ok((v, _)) = push::probe(&cfg) {
                dash_version = v;
                probed = collect::now_secs();
            }
        }

        let hard_missing = check_list.iter().any(|c| c.state == "missing");
        let status = if !result.ok {
            fails += 1;
            tray::Status::Error
        } else if hard_missing || !result.registered || !snap.ss_ok {
            pushes += 1;
            tray::Status::Warn
        } else {
            pushes += 1;
            tray::Status::Ok
        };
        let last_ok = if result.ok {
            Some(collect::now_secs())
        } else {
            None
        };

        let msg = result.message.clone();
        let dash = dash_version.clone();
        let checks_now = check_list.clone();
        let procs = snap.processes;
        let ss_ok = snap.ss_ok;
        let (cpu, mem_used, mem_total, rx, tx) =
            (snap.cpu, snap.mem_used, snap.mem_total, snap.rx, snap.tx);
        let autostart = desktop::autostart_enabled();
        let (n_push, n_fail) = (pushes, fails);
        let ok = result.ok;
        let registered = result.registered;

        // Alle 2 s ein Update: ksni schickt nur Aenderungen ueber D-Bus.
        handle.update(move |t| {
            t.cpu = cpu;
            t.mem_used = mem_used;
            t.mem_total = mem_total;
            t.rx = rx;
            t.tx = tx;
            t.checks = checks_now;
            t.last_msg = msg;
            t.status = status;
            t.pushes = n_push;
            t.fails = n_fail;
            t.processes = procs;
            t.ss_ok = ss_ok;
            t.autostart = autostart;
            if last_ok.is_some() {
                t.last_ok = last_ok;
            }
            if !dash.is_empty() {
                t.dashboard_version = dash;
            }
        });

        let line = format!(
            "[netspy] push #{}: {} ({} ms, cpu {:.1} %, ↓ {} ↑ {}, {} processes, ss {})",
            pushes + fails,
            result.message,
            result.ms,
            snap.cpu,
            format_rate(snap.rx),
            format_rate(snap.tx),
            procs,
            if snap.ss_ok { "ok" } else { "failed" }
        );
        // Erste Meldung und jeder Fehler ins Terminal/Journal, danach nur
        // Zustandswechsel - sonst laeuft das Log alle 2 s zu.
        if pushes + fails == 1 || !ok || !registered {
            println!("{line}");
        }

        // Schlafen in kleinen Schritten, damit "Push now" sofort greift.
        let until = std::time::Instant::now() + Duration::from_secs(cfg.interval_sec);
        while std::time::Instant::now() < until {
            if push_now.swap(false, std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn format_rate(bps: f64) -> String {
    let units = ["B/s", "KB/s", "MB/s", "GB/s"];
    let mut v = bps;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < units.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{v:.0} {}", units[i])
    } else {
        format!("{v:.1} {}", units[i])
    }
}

fn current_exe_string() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "netspy-tray".to_string())
}

fn help() {
    println!(
        "netspy-tray {VERSION} - NetSpy desktop agent (tray)\n\n\
         usage: netspy-tray [option]\n\n\
         no option   start the tray (no window, autostart optional)\n\
         --check     print the permission checks and exit (1 = something missing)\n\
         --once      print the payload that would be pushed\n\
         --push      push once, print the dashboard's answer\n\
         --config    print the config path and content\n\
         --autostart on|off|status\n\
                     write or remove the XDG autostart entry (no tray needed)\n\
         --help      this text\n\n\
         config: {}\n\
         docs  : desktop/netspy-tray/README.md",
        Config::path().display()
    );
}

fn cmd_check() -> ! {
    let (cfg, _) = Config::load();
    let list = checks::run_all(&cfg.token, &current_exe_string());
    println!("NetSpy tray {VERSION} - permission checks\n");
    for c in &list {
        println!("  {} {}", state_mark(c.state), c.label);
        println!("      {}", c.detail);
        if !c.hint.is_empty() && !c.ok() {
            for line in c.hint.lines() {
                println!("      > {line}");
            }
        }
    }
    let missing = list.iter().filter(|c| c.state == "missing").count();
    println!(
        "\n{} of {} checks ok, {} missing",
        list.iter().filter(|c| c.ok()).count(),
        list.len(),
        missing
    );
    std::process::exit(if missing > 0 { 1 } else { 0 });
}

/// Two ticks: the first only primes the counters, the second has real rates.
fn sample_once(cfg: &Config) -> collect::Snapshot {
    let mut c = collect::Collector::new(VERSION, &cfg.hostname, cfg.uplink_list());
    let _ = c.tick();
    std::thread::sleep(Duration::from_millis(1100));
    c.tick()
}

fn cmd_once() -> ! {
    let (cfg, _) = Config::load();
    let snap = sample_once(&cfg);
    let mut payload = snap.payload.clone();
    payload["permissions"] = Value::Array(
        checks::run_all(&cfg.token, &current_exe_string())
            .iter()
            .map(|c| c.to_json())
            .collect(),
    );
    payload["client"] = Value::String(format!("netspy-tray {VERSION}"));
    payload["push"] = Value::Bool(true);
    println!("{}", serde_json::to_string_pretty(&payload).unwrap());
    std::process::exit(0);
}

fn cmd_push() -> ! {
    let (cfg, notes) = Config::load();
    for n in notes {
        eprintln!("[netspy] config: {n}");
    }
    let snap = sample_once(&cfg);
    let mut payload = snap.payload.clone();
    let list = checks::run_all(&cfg.token, &current_exe_string());
    payload["permissions"] = Value::Array(list.iter().map(|c| c.to_json()).collect());
    payload["client"] = Value::String(format!("netspy-tray {VERSION}"));
    payload["push"] = Value::Bool(true);
    println!(
        "[netspy] {} processes, {} interfaces, ss {}",
        snap.processes,
        snap.payload["interfaces"].as_array().map(|a| a.len()).unwrap_or(0),
        if snap.ss_ok {
            "ok".to_string()
        } else {
            format!("failed ({})", snap.ss_error.clone().unwrap_or_default())
        }
    );
    println!("[netspy] posting to {}", cfg.ingest_url());
    let res = push::push(&cfg, &payload);
    println!(
        "[netspy] {} - {} ({} ms)",
        if res.ok { "accepted" } else { "FAILED" },
        res.message,
        res.ms
    );
    std::process::exit(if res.ok { 0 } else { 1 });
}

fn cmd_autostart(rest: &[String]) -> ! {
    // Headless repair path: the menu lives in the tray icon, and a passive item
    // is invisible in Cinnamon — so the fix for a broken autostart entry must be
    // reachable without a visible icon.
    let arg = rest.first().map(|s| s.as_str()).unwrap_or("");
    match arg {
        "on" => match desktop::set_autostart(true) {
            Ok(msg) => {
                println!("{msg}");
                println!("{}", desktop::autostart_path().display());
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        "off" => match desktop::set_autostart(false) {
            Ok(msg) => {
                println!("{msg}");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        "status" => {
            let path = desktop::autostart_path();
            println!(
                "{}: {}",
                path.display(),
                if path.exists() { "enabled" } else { "off" }
            );
            std::process::exit(0);
        }
        other => {
            eprintln!("usage: netspy-tray --autostart on|off|status (got: {other})");
            std::process::exit(2);
        }
    }
}

fn cmd_config() -> ! {
    let (cfg, notes) = Config::load();
    for n in notes {
        println!("[netspy] {n}");
    }
    println!("{}", cfg.sanitized());
    match std::fs::read_to_string(&cfg.path) {
        Ok(text) => println!("\n--- {} ---\n{text}", cfg.path.display()),
        Err(e) => println!("\ncannot read {}: {e}", cfg.path.display()),
    }
    std::process::exit(0);
}
