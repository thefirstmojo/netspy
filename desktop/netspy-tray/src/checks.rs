//! What this desktop is allowed to read - and what to do when something is
//! missing. The tray shows this list; the same list travels with every push so
//! the dashboard can answer "why does this host look thin?".

use serde_json::{json, Value};

#[derive(Clone)]
pub struct Check {
    pub id: &'static str,
    /// short label for the tray menu
    pub label: String,
    /// ok | limited | missing
    pub state: &'static str,
    pub detail: String,
    /// Empty when nothing has to be done.
    pub hint: String,
}

impl Check {
    pub fn ok(&self) -> bool {
        self.state == "ok"
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "state": self.state,
            "detail": self.detail,
            "hint": self.hint,
        })
    }

    /// Tray label: a symbol per state plus the reason, so the menu can be read
    /// without opening anything.
    pub fn tray_label(&self) -> String {
        let mark = match self.state {
            "ok" => "✔",
            "limited" => "◐",
            _ => "✖",
        };
        format!("{mark} {}", self.label)
    }
}

fn readable(path: &str) -> bool {
    std::fs::File::open(path).is_ok()
}

fn count_procs() -> usize {
    std::fs::read_dir("/proc")
        .map(|d| {
            d.flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .chars()
                        .all(|c| c.is_ascii_digit())
                })
                .count()
        })
        .unwrap_or(0)
}

/// (installed, sockets with an owner, connections seen) from `ss -tinpe`.
fn ss_visibility() -> (bool, usize, usize) {
    let out = match std::process::Command::new("ss").arg("-tinpe").output() {
        Ok(o) => o,
        Err(_) => return (false, 0, 0),
    };
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let mut with_owner = 0usize;
    let mut estab = 0usize;
    for line in text.lines() {
        if line.starts_with("ESTAB") {
            estab += 1;
        }
        if line.contains("users:((") {
            with_owner += 1;
        }
    }
    (true, with_owner, estab)
}

/// (readable, total) for /proc/<pid>/io over the whole process table. The
/// kernel only lets a process read another process's counters with CAP_SYS_PTRACE
/// (or as root), so without that capability only your own rows appear.
fn disk_io_visibility() -> (usize, usize) {
    let mut total = 0usize;
    let mut ok = 0usize;
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return (0, 0);
    };
    for e in dir.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.parse::<u32>().is_err() {
            continue;
        }
        total += 1;
        if std::fs::File::open(format!("/proc/{name}/io")).is_ok() {
            ok += 1;
        }
    }
    (ok, total)
}

pub fn run_all(token: &str, binary: &str) -> Vec<Check> {
    let mut out = Vec::new();
    let euid = unsafe { libc::geteuid() };

    // --- Host-Metriken: die Basis, immer lesbar ---------------------------
    let missing: Vec<&str> = ["/proc/stat", "/proc/meminfo", "/proc/net/dev", "/proc/diskstats"]
        .into_iter()
        .filter(|p| !readable(p))
        .collect();
    out.push(if missing.is_empty() {
        Check {
            id: "host",
            label: "Host metrics (CPU, RAM, network, disk)".into(),
            state: "ok",
            detail: "readable: /proc/stat, /proc/meminfo, /proc/net/dev, /proc/diskstats".into(),
            hint: String::new(),
        }
    } else {
        Check {
            id: "host",
            label: "Host metrics (CPU, RAM, network, disk)".into(),
            state: "missing",
            detail: format!("not readable: {}", missing.join(", ")),
            hint: "The tray reads /proc directly - this should never fail. Is /proc mounted \
                   (e.g. inside a very restricted container)?"
                .into(),
        }
    });

    // --- Prozessliste -----------------------------------------------------
    let procs = count_procs();
    out.push(if procs > 0 && readable("/proc/self/stat") {
        Check {
            id: "processes",
            label: "Process list (CPU per process)".into(),
            state: "ok",
            detail: format!("{procs} processes visible"),
            hint: String::new(),
        }
    } else {
        Check {
            id: "processes",
            label: "Process list (CPU per process)".into(),
            state: "missing",
            detail: "/proc/<pid>/stat is not readable".into(),
            hint: "Run the tray as a normal user on the desktop; /proc must be mounted at /proc."
                .into(),
        }
    });

    // --- Füllstände -------------------------------------------------------
    let mounts = readable("/proc/mounts");
    out.push(if mounts {
        Check {
            id: "storage",
            label: "Fill levels (storage)".into(),
            state: "ok",
            detail: "/proc/mounts + statvfs readable".into(),
            hint: String::new(),
        }
    } else {
        Check {
            id: "storage",
            label: "Fill levels (storage)".into(),
            state: "missing",
            detail: "/proc/mounts is not readable".into(),
            hint: "statvfs needs a readable /proc/mounts - check the mount namespaces of the \
                   shell that started the tray."
                .into(),
        }
    });

    // --- Netz pro Prozess: braucht ss + Rechte auf fremde PIDs -----------
    let (ss_installed, ss_users, ss_estab) = ss_visibility();
    out.push(if !ss_installed {
        Check {
            id: "procnet",
            label: "Network per process (ss -tinpe)".into(),
            state: "missing",
            detail: "the ss command is not installed, so per-process network is missing".into(),
            hint: "Install iproute2, then restart the tray:\n\n    sudo apt install iproute2\n\n\
                   Without ss the dashboard only shows the host rate (row 'rest')."
                .into(),
        }
    } else if ss_estab > 0 && ss_users == 0 && euid != 0 {
        Check {
            id: "procnet",
            label: "Network per process (ss -tinpe)".into(),
            state: "limited",
            detail: format!(
                "ss sees {ss_estab} connections but no socket owner - the dashboard gets the \
                 host rate only (row 'rest')"
            ),
            hint: format!(
                "Socket owners of other users are root-only. Either start the tray as root, or \
                 give the binary the capability once:\n\n    sudo setcap \
                 cap_sys_ptrace,cap_dac_read_search+ep {bin}\n\nthen restart the tray from the \
                 menu. Nothing else is affected - the numbers are identical to a container \
                 agent once this is set.",
                bin = binary
            ),
        }
    } else {
        Check {
            id: "procnet",
            label: "Network per process (ss -tinpe)".into(),
            state: "ok",
            detail: format!(
                "ss reports {ss_users} sockets with owner ({ss_estab} connections seen{})",
                if euid == 0 { ", running as root" } else { "" }
            ),
            hint: String::new(),
        }
    });

    // --- Disk-I/O pro Prozess: braucht Rechte auf fremde PIDs -------------
    let (io_read, io_probed) = disk_io_visibility();
    out.push(if io_probed == 0 {
        Check {
            id: "diskio",
            label: "Disk I/O per process (/proc/<pid>/io)".into(),
            state: "missing",
            detail: "/proc/<pid>/io is not readable for any process".into(),
            hint: "The tray reads /proc directly - check that /proc is mounted and not hidden \
                   by a sandbox (Flatpak/Snap would do that)."
                .into(),
        }
    } else if io_read < io_probed && euid != 0 {
        Check {
            id: "diskio",
            label: "Disk I/O per process (/proc/<pid>/io)".into(),
            state: "limited",
            detail: format!(
                "readable for {io_read} of {io_probed} processes - only your own processes \
                 get disk rows"
            ),
            hint: format!(
                "Same capability as the network rows:\n\n    sudo setcap \
                 cap_sys_ptrace,cap_dac_read_search+ep {bin}\n\nthen restart the tray.",
                bin = binary
            ),
        }
    } else {
        Check {
            id: "diskio",
            label: "Disk I/O per process (/proc/<pid>/io)".into(),
            state: "ok",
            detail: format!("readable for {io_read} of {io_probed} processes"),
            hint: String::new(),
        }
    });

    // --- Token ------------------------------------------------------------
    out.push(if token.trim().is_empty() {
        Check {
            id: "token",
            label: "Token for the dashboard push".into(),
            state: "missing",
            detail: "no token configured - the dashboard answers 401".into(),
            hint: "Open the config from the tray menu and paste the AGENT_TOKEN of the NetSpy \
                   web container:\n\n    token = \"...\"\n\nThe same token the agent containers \
                   use (MCP_TOKEN is a different one)."
                .into(),
        }
    } else {
        Check {
            id: "token",
            label: "Token for the dashboard push".into(),
            state: "ok",
            detail: "token set".into(),
            hint: String::new(),
        }
    });

    // --- Docker: nur Info -------------------------------------------------
    out.push(match crate::collect::docker_socket() {
        Some(p) => Check {
            id: "docker",
            label: "Docker socket (container mapping)".into(),
            state: "limited",
            detail: format!("{p} found - containers are not part of a desktop push"),
            hint: "Per-process network, CPU/RAM and disk I/O are collected in full. Container \
                   mapping stays with the Linux container agent (it needs the namespace of \
                   each container) - on a desktop the rows are attached to the process itself."
                .into(),
        },
        None => Check {
            id: "docker",
            label: "Docker socket (container mapping)".into(),
            state: "ok",
            detail: "no docker on this desktop - nothing to map".into(),
            hint: String::new(),
        },
    });

    out
}

/// The lines the tray shows as a notification when the user asks for help.
pub fn help_text(checks: &[Check]) -> String {
    let bad: Vec<&Check> = checks.iter().filter(|c| !c.ok()).collect();
    if bad.is_empty() {
        return "All good: every permission this client needs is present and the push \
                sends the full set."
            .to_string();
    }
    let mut s = String::new();
    for c in bad {
        s.push_str(&format!("{}\n{}\n", c.label, c.detail));
        if !c.hint.is_empty() {
            s.push_str(&format!("\n{c}\n\n", c = c.hint));
        }
        s.push_str("---\n");
    }
    s
}
