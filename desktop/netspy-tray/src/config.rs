//! Config file for the tray agent: `~/.config/netspy/tray.conf`.
//!
//! Deliberately a plain `key = value` file with `#` comments instead of JSON:
//! the user is supposed to open it in an editor from the tray menu.

use std::io::Write;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    /// Base URL of the NetSpy dashboard, e.g. http://192.168.2.101:8090
    pub dashboard: String,
    /// Same token the NetSpy web container has as AGENT_TOKEN
    pub token: String,
    /// Push interval in seconds (1..60)
    pub interval_sec: u64,
    /// Empty = use the system hostname
    pub hostname: String,
    /// Interfaces that count as the host rate ("eth0,wlan0"). Empty = ask the
    /// default route, exactly like the server agent does.
    pub uplink: String,
    pub path: PathBuf,
}

pub const DEFAULT_DASHBOARD: &str = "http://192.168.2.101:8090";

impl Config {
    pub fn path() -> PathBuf {
        let base = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("netspy").join("tray.conf")
    }

    pub fn template(path: PathBuf) -> Config {
        Config {
            dashboard: DEFAULT_DASHBOARD.to_string(),
            token: String::new(),
            interval_sec: 2,
            hostname: String::new(),
            uplink: String::new(),
            path,
        }
    }

    /// Reads the file. A missing file is not an error: it is created with the
    /// template so the user has something to edit.
    pub fn load() -> (Config, Vec<String>) {
        let path = Config::path();
        let mut notes = Vec::new();
        let mut cfg = Config::template(path.clone());
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                for (no, raw) in text.lines().enumerate() {
                    let line = strip_comment(raw).trim().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    let Some((key, value)) = line.split_once('=') else {
                        notes.push(format!("line {}: no '=' - ignored", no + 1));
                        continue;
                    };
                    let (key, value) = (key.trim().to_lowercase(), unquote(value.trim()));
                    match key.as_str() {
                        "dashboard" | "url" => cfg.dashboard = value,
                        "token" => cfg.token = value,
                        "hostname" => cfg.hostname = value,
                        "uplink" | "uplink_ifaces" => cfg.uplink = value,
                        "interval" | "interval_sec" => match value.parse::<u64>() {
                            Ok(v) if (1..=60).contains(&v) => cfg.interval_sec = v,
                            _ => notes.push(format!(
                                "line {}: interval must be 1..60 - keeping {}",
                                no + 1,
                                cfg.interval_sec
                            )),
                        },
                        other => notes.push(format!("line {}: unknown key '{other}'", no + 1)),
                    }
                }
            }
            Err(_) => {
                let _ = cfg.save();
                notes.push(format!("created {} - add the token", path.display()));
            }
        }
        cfg.dashboard = cfg.dashboard.trim_end_matches('/').to_string();
        if cfg.hostname.trim().is_empty() {
            cfg.hostname = system_hostname();
        }
        (cfg, notes)
    }

    /// Written 0600: the file carries the token.
    pub fn save(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let body = format!(
            "# NetSpy tray agent - what this desktop reports to the dashboard.\n\
             #\n\
             # dashboard = base url of the NetSpy web container (the machine\n\
             #             running the dashboard, not this desktop)\n\
             # token     = AGENT_TOKEN of that container. Without it the\n\
             #             dashboard refuses the push (401) - that is on\n\
             #             purpose, otherwise anyone in the LAN could inject\n\
             #             a host with invented numbers.\n\
             # hostname  = name shown in the dashboard; empty = system name\n\
             # uplink    = interfaces counted as host traffic, comma separated\n\
             #             (empty = default route, then br0/bond0, then eth*/enp*)\n\
             # interval  = seconds between two pushes (1..60)\n\
             \n\
             dashboard = \"{}\"\n\
             token     = \"{}\"\n\
             hostname  = \"{}\"\n\
             uplink    = \"{}\"\n\
             interval  = {}\n",
            self.dashboard,
            self.token,
            self.hostname_or_empty(),
            self.uplink,
            self.interval_sec
        );
        let mut f = std::fs::File::create(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        f.write_all(body.as_bytes())
    }

    fn hostname_or_empty(&self) -> String {
        if self.hostname == system_hostname() {
            String::new()
        } else {
            self.hostname.clone()
        }
    }

    pub fn ingest_url(&self) -> String {
        format!("{}/api/ingest", self.dashboard)
    }

    /// `uplink = eth0, wlan0` -> ["eth0", "wlan0"]; empty means "detect".
    pub fn uplink_list(&self) -> Vec<String> {
        self.uplink
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn sanitized(&self) -> String {
        let mut c = self.clone();
        if !c.token.is_empty() {
            c.token = "***".to_string();
        }
        format!(
            "dashboard = {}\ntoken = {}\nhostname = {}\nuplink = {}\ninterval = {}\nfile = {}",
            c.dashboard,
            if c.token.is_empty() { "(empty)" } else { "*** set ***" },
            c.hostname,
            if c.uplink.is_empty() { "(auto)" } else { c.uplink.as_str() },
            c.interval_sec,
            c.path.display()
        )
    }
}

pub fn system_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Drops a trailing `# comment` that is not inside quotes.
fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let bytes: Vec<char> = line.chars().collect();
    for (i, c) in bytes.iter().enumerate() {
        match c {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => {
                return &line[..i];
            }
            _ => {}
        }
    }
    line
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    let v = v.strip_prefix('"').unwrap_or(v);
    let v = v.strip_suffix('"').unwrap_or(v);
    v.trim().to_string()
}
