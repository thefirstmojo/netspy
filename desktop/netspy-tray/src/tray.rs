//! The tray icon: one status block, a permissions submenu, autostart toggle
//! and restart/quit. No window, everything reachable in two clicks.
//!
//! ksni 0.2 draws the icon via StatusNotifierItem (D-Bus). The sampling worker
//! lives in its own thread and writes into the tray through `Handle::update`.

use crate::checks::{self, Check};
use crate::config::Config;
use crate::desktop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ksni::menu::{CheckmarkItem, MenuItem, StandardItem, SubMenu};
use ksni::{Icon, Status as SniStatus, ToolTip, Tray};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq)]
pub enum Status {
    Starting,
    Ok,
    Warn,
    Error,
}

/// Everything the tray shows. Plain data on purpose: the worker thread fills it
/// through `handle.update(...)` and the menu is rebuilt from it on every change.
pub struct NetSpyTray {
    pub hostname: String,
    pub dashboard: String,
    pub config_path: String,
    pub interval: u64,
    pub status: Status,
    pub checks: Vec<Check>,
    pub cpu: f64,
    pub mem_used: u64,
    pub mem_total: u64,
    pub rx: f64,
    pub tx: f64,
    pub last_ok: Option<f64>,
    pub last_msg: String,
    pub pushes: u64,
    pub fails: u64,
    /// process rows with traffic in the last push
    pub processes: usize,
    /// ss -tinpe worked (per-process network available)
    pub ss_ok: bool,
    /// set by the menu, cleared by the worker: push without waiting
    pub push_now: Arc<AtomicBool>,
    pub dashboard_version: String,
    pub autostart: bool,
}

impl NetSpyTray {
    pub fn new(cfg: &Config, checks: Vec<Check>) -> NetSpyTray {
        NetSpyTray {
            hostname: cfg.hostname.clone(),
            dashboard: cfg.dashboard.clone(),
            config_path: cfg.path.display().to_string(),
            interval: cfg.interval_sec,
            status: Status::Starting,
            checks,
            cpu: 0.0,
            mem_used: 0,
            mem_total: 0,
            rx: 0.0,
            tx: 0.0,
            last_ok: None,
            last_msg: "starting".to_string(),
            pushes: 0,
            fails: 0,
            processes: 0,
            ss_ok: false,
            push_now: Arc::new(AtomicBool::new(false)),
            dashboard_version: String::new(),
            autostart: desktop::autostart_enabled(),
        }
    }

    fn age_line(&self) -> String {
        match self.last_ok {
            Some(ts) => {
                let age = now_secs() - ts;
                if age < 2.0 {
                    "just now".to_string()
                } else if age < 120.0 {
                    format!("{age:.0} s ago")
                } else {
                    format!("{:.0} min ago", age / 60.0)
                }
            }
            None => "never".to_string(),
        }
    }

    fn status_line(&self) -> String {
        match self.status {
            Status::Starting => "● starting…".to_string(),
            Status::Ok => format!("● push ok — {}, {} sent", self.age_line(), self.pushes),
            Status::Warn => format!("◐ {} — {}", self.last_msg, self.age_line()),
            Status::Error => format!("✖ {} — last ok {}", self.last_msg, self.age_line()),
        }
    }

    fn metrics_line(&self) -> String {
        format!(
            "CPU {:.1} %  ·  RAM {} / {}  ·  ↓ {} ↑ {}",
            self.cpu,
            human_bytes(self.mem_used),
            human_bytes(self.mem_total),
            human_rate(self.rx),
            human_rate(self.tx)
        )
    }

    fn missing(&self) -> Vec<Check> {
        self.checks
            .iter()
            .filter(|c| c.state == "missing")
            .cloned()
            .collect()
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn human_rate(bps: f64) -> String {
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

fn human_bytes(b: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < units.len() {
        v /= 1024.0;
        i += 1;
    }
    if i <= 2 {
        format!("{v:.0} {}", units[i])
    } else {
        format!("{v:.1} {}", units[i])
    }
}

impl Tray for NetSpyTray {
    fn id(&self) -> String {
        "netspy-tray".to_string()
    }

    fn title(&self) -> String {
        "NetSpy".to_string()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn status(&self) -> SniStatus {
        // Every variant is spelled out on purpose: a catch-all `_` sent a new
        // state silently to `Passive`, and Cinnamon hides passive items — the
        // icon vanished while the tray kept pushing fine. A new variant must
        // break the build here instead of disappearing in the panel.
        match self.status {
            Status::Ok => SniStatus::Active,
            Status::Warn => SniStatus::NeedsAttention,
            Status::Error => SniStatus::NeedsAttention,
            Status::Starting => SniStatus::Passive,
        }
    }

    fn icon_name(&self) -> String {
        match self.status {
            Status::Ok => "network-transmit-receive".to_string(),
            Status::Starting => "network-idle".to_string(),
            Status::Warn => "network-wireless-acquiring".to_string(),
            Status::Error => "network-offline".to_string(),
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![dot_icon(self.status)]
    }

    fn tool_tip(&self) -> ToolTip {
        let missing = self.missing().len();
        let mut text = self.status_line();
        text.push('\n');
        text.push_str(&self.metrics_line());
        text.push_str(&format!(
            "\nPermissions: {} of {} ok{}",
            self.checks.len() - missing,
            self.checks.len(),
            if missing > 0 {
                "  — open the menu for details"
            } else {
                ""
            }
        ));
        text.push_str(&format!(
            "\nPer process: {} apps with traffic ({})",
            self.processes,
            if self.ss_ok { "network per process on" } else { "network per process unavailable" }
        ));
        text.push_str(&format!("\nDashboard: {}", self.dashboard));
        ToolTip {
            title: format!("NetSpy — {}", self.hostname),
            description: text,
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = Vec::new();

        items.push(MenuItem::Standard(StandardItem {
            label: format!("NetSpy · {}", self.hostname),
            enabled: false,
            ..Default::default()
        }));
        items.push(MenuItem::Standard(StandardItem {
            label: self.status_line(),
            enabled: false,
            ..Default::default()
        }));
        items.push(MenuItem::Standard(StandardItem {
            label: self.metrics_line(),
            enabled: false,
            ..Default::default()
        }));
        items.push(MenuItem::Standard(StandardItem {
            label: if self.dashboard_version.is_empty() {
                format!("every {} s → {}", self.interval, self.dashboard)
            } else {
                format!(
                    "every {} s → {} (dashboard {})",
                    self.interval, self.dashboard, self.dashboard_version
                )
            },
            enabled: false,
            ..Default::default()
        }));
        items.push(MenuItem::Separator);

        // --- Rechte: jeder Punkt erkläert sich beim Anklicken -------------
        let sub: Vec<MenuItem<Self>> = self
            .checks
            .iter()
            .map(|c| {
                let c = c.clone();
                MenuItem::Standard(StandardItem {
                    label: c.tray_label(),
                    activate: Box::new(move |_| {
                        if c.ok() {
                            desktop::notify(
                                &format!("{} — ok", c.label),
                                &format!("{}\n\nNothing to do.", c.detail),
                            );
                        } else {
                            desktop::notify(
                                &format!("{} — {}", c.label, c.state),
                                &format!("{}\n\n{}", c.detail, c.hint),
                            );
                        }
                    }),
                    ..Default::default()
                })
            })
            .collect();
        let missing = self.missing();
        items.push(MenuItem::SubMenu(SubMenu {
            label: if missing.is_empty() {
                format!("Permissions: all {} ok", self.checks.len())
            } else {
                format!("Permissions: {} missing", missing.len())
            },
            icon_name: if missing.is_empty() {
                "emblem-ok".to_string()
            } else {
                "dialog-warning".to_string()
            },
            submenu: sub,
            ..Default::default()
        }));

        let help_checks = self.checks.clone();
        let help_missing = !missing.is_empty();
        items.push(MenuItem::Standard(StandardItem {
            label: if help_missing {
                "Help — what is missing and how to fix it".to_string()
            } else {
                "Help (everything works)".to_string()
            },
            icon_name: "help-browser".to_string(),
            activate: Box::new(move |_| {
                desktop::notify("NetSpy — help", &checks::help_text(&help_checks));
            }),
            ..Default::default()
        }));

        items.push(MenuItem::Separator);

        let dash = self.dashboard.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Open dashboard".to_string(),
            icon_name: "applications-internet".to_string(),
            activate: Box::new(move |_| desktop::open(&dash)),
            ..Default::default()
        }));

        let cfg_path = self.config_path.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Edit configuration".to_string(),
            icon_name: "document-edit".to_string(),
            activate: Box::new(move |_| desktop::open(&cfg_path)),
            ..Default::default()
        }));

        items.push(MenuItem::Checkmark(CheckmarkItem {
            label: "Start with the desktop (autostart)".to_string(),
            checked: self.autostart,
            activate: Box::new(|tray: &mut NetSpyTray| {
                let on = !desktop::autostart_enabled();
                let msg = match desktop::set_autostart(on) {
                    Ok(m) => m,
                    Err(e) => format!("Autostart could not be changed: {e}"),
                };
                tray.autostart = desktop::autostart_enabled();
                desktop::notify("NetSpy", &msg);
            }),
            ..Default::default()
        }));

        items.push(MenuItem::Separator);

        items.push(MenuItem::Standard(StandardItem {
            label: "Push now".to_string(),
            icon_name: "go-up".to_string(),
            activate: Box::new(|tray: &mut NetSpyTray| {
                tray.push_now.store(true, Ordering::Relaxed);
            }),
            ..Default::default()
        }));

        items.push(MenuItem::Standard(StandardItem {
            label: "Restart agent".to_string(),
            icon_name: "view-refresh".to_string(),
            activate: Box::new(|_| desktop::restart_in_place()),
            ..Default::default()
        }));

        items.push(MenuItem::Standard(StandardItem {
            label: "Quit (stop the agent)".to_string(),
            icon_name: "application-exit".to_string(),
            activate: Box::new(|_| std::process::exit(0)),
            ..Default::default()
        }));

        items
    }
}

/// A 22x22 dot in the state colour: a drawn dot means the same thing in every
/// icon theme, which a themed icon does not.
fn dot_icon(status: Status) -> Icon {
    const SIZE: i32 = 22;
    let (r, g, b) = match status {
        Status::Ok => (0x2e, 0xc4, 0x4b),
        Status::Starting => (0x9e, 0x9e, 0x9e),
        Status::Warn => (0xf5, 0xa6, 0x23),
        Status::Error => (0xe0, 0x3a, 0x3a),
    };
    let mut data = vec![0u8; (SIZE * SIZE * 4) as usize];
    let c = (SIZE as f32 - 1.0) / 2.0;
    let radius = SIZE as f32 / 2.0 - 1.5;
    let inner = radius - 2.5;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let d = (dx * dx + dy * dy).sqrt();
            if d > radius {
                continue;
            }
            let idx = ((y * SIZE + x) * 4) as usize;
            // ARGB32, Netzwerk-Byte-Reihenfolge: A, R, G, B
            data[idx] = 0xff;
            if d >= inner {
                data[idx + 1] = r;
                data[idx + 2] = g;
                data[idx + 3] = b;
            } else {
                data[idx + 1] = (r as u16 * 3 / 4) as u8;
                data[idx + 2] = (g as u16 * 3 / 4) as u8;
                data[idx + 3] = (b as u16 * 3 / 4) as u8;
            }
        }
    }
    Icon { width: SIZE, height: SIZE, data }
}
