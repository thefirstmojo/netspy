//! Desktop integration: autostart entry, notifications, opening things,
//! single instance, restart-in-place.
//!
//! All of it via the standard tools every Cinnamon/Xfce/GNOME desktop has -
//! no extra crates, nothing to install.

use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::Command;

pub fn config_dir() -> PathBuf {
    crate::config::Config::path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn autostart_dir() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("autostart")
}

pub fn autostart_path() -> PathBuf {
    autostart_dir().join("netspy-tray.desktop")
}

pub fn autostart_enabled() -> bool {
    autostart_path().exists()
}

/// Writes (or removes) the XDG autostart entry. This is the mechanism every
/// desktop honours without systemd user lingering.
pub fn set_autostart(on: bool) -> Result<String, String> {
    let path = autostart_path();
    if !on {
        return match fs::remove_file(&path) {
            Ok(_) => Ok("Autostart disabled".to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok("Autostart was already off".to_string())
            }
            Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
        };
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve own path: {e}"))?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let body = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=NetSpy Tray\n\
         Comment=Reports this desktop's metrics to the NetSpy dashboard\n\
         Exec={}\n\
         Icon=network-transmit-receive\n\
         Terminal=false\n\
         Categories=System;Monitor;\n\
         X-GNOME-Autostart-enabled=true\n",
        exe.display()
    );
    fs::write(&path, body).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(format!("Autostart enabled ({})", path.display()))
}

/// Desktop notification; silently ignored when notify-send is missing.
pub fn notify(summary: &str, body: &str) {
    let _ = Command::new("notify-send")
        .args(["-a", "NetSpy", "-i", "network-transmit-receive", summary, body])
        .status();
}

pub fn open(target: &str) {
    let _ = Command::new("xdg-open").arg(target).status();
}

/// Replaces the running process with a fresh one - same pid, no gap, no second
/// instance fighting the lock.
pub fn restart_in_place() -> ! {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            notify("NetSpy", &format!("Cannot restart: {e}"));
            std::process::exit(1);
        }
    };
    let c_exe = match std::ffi::CString::new(exe.to_string_lossy().as_bytes()) {
        Ok(c) => c,
        Err(_) => {
            notify("NetSpy", "Cannot restart: path is not usable");
            std::process::exit(1);
        }
    };
    let args = [c_exe.clone()];
    let ptrs: Vec<*const libc::c_char> = args
        .iter()
        .map(|a| a.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    unsafe {
        libc::execv(c_exe.as_ptr(), ptrs.as_ptr());
    }
    notify("NetSpy", "Restart failed - please start the tray again");
    std::process::exit(1);
}

/// Keeps a second instance from adding a second tray icon. The lock lives in
/// the config folder and is released by the kernel when the process ends.
pub struct InstanceLock {
    _file: fs::File,
}

pub fn single_instance() -> Option<InstanceLock> {
    let dir = config_dir();
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("tray.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Some(InstanceLock { _file: file })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The autostart entry is the one artifact a headless install can get wrong
    /// silently (a stale `Exec=` line kills the tray at the next login). The
    /// generator reads `XDG_CONFIG_HOME`, so the whole write/remove cycle is
    /// testable without a desktop session.
    #[test]
    fn autostart_writes_current_exe_then_removes_it() {
        let dir = std::env::temp_dir().join(format!("netspy-autostart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        std::env::set_var("XDG_CONFIG_HOME", &dir);

        let path = autostart_path();
        assert_eq!(path, dir.join("autostart").join("netspy-tray.desktop"));
        assert!(!autostart_enabled());

        let msg = set_autostart(true).expect("write must succeed");
        assert!(msg.contains("Autostart enabled"), "msg: {msg}");
        assert!(autostart_enabled());

        let body = fs::read_to_string(&path).expect("entry must exist");
        let exe = std::env::current_exe().unwrap().display().to_string();
        assert!(
            body.contains(&format!("Exec={exe}")),
            "Exec must point at this binary ({exe}), body:\n{body}"
        );
        assert!(
            body.contains("Reports this desktop's metrics"),
            "template comment missing, body:\n{body}"
        );
        assert!(
            !body.contains("NoDisplay"),
            "the legacy NoDisplay line must not come back, body:\n{body}"
        );

        let msg = set_autostart(false).expect("remove must succeed");
        assert_eq!(msg, "Autostart disabled");
        assert!(!path.exists(), "entry must be gone");
        assert_eq!(
            set_autostart(false).expect("second remove is not an error"),
            "Autostart was already off"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
