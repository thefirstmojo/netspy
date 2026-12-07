//! One push to the dashboard: `POST <dashboard>/api/ingest` with the agent
//! token. Blocking and small - no async runtime, the tray only needs a few
//! hundred milliseconds every couple of seconds.

use crate::config::Config;
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct PushResult {
    pub ok: bool,
    /// Short line for the tray, e.g. "registered" or the server's hint.
    pub message: String,
    /// False when the dashboard does not list this host yet.
    pub registered: bool,
    pub ms: u128,
}

pub fn push(cfg: &Config, payload: &Value) -> PushResult {
    let started = std::time::Instant::now();
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(4))
        .timeout(Duration::from_secs(6))
        .build();
    let res = agent
        .post(&cfg.ingest_url())
        .set("X-Agent-Token", cfg.token.trim())
        .set("Content-Type", "application/json")
        .send_json(payload);

    let ms = started.elapsed().as_millis();
    match res {
        Ok(resp) => {
            let body: Value = resp.into_json().unwrap_or(Value::Null);
            let registered = body
                .get("registered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut message = if registered {
                "accepted".to_string()
            } else {
                "accepted, but the host is not in the server list".to_string()
            };
            if let Some(hint) = body.get("hint").and_then(|v| v.as_str()) {
                message = format!("{message} ({hint})");
            }
            PushResult { ok: true, message, registered, ms }
        }
        // 4xx/5xx: the dashboard answered and said no - that is a result, not
        // a network failure, and the reason matters for the status line.
        Err(ureq::Error::Status(code, resp)) => {
            let body: Value = resp.into_json().unwrap_or(Value::Null);
            let mut msg = body
                .get("error")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("HTTP {code}"));
            if let Some(hint) = body.get("hint").and_then(|v| v.as_str()) {
                msg = format!("{msg} - {hint}");
            }
            PushResult { ok: false, message: format!("{code}: {msg}"), registered: false, ms }
        }
        Err(e) => PushResult {
            ok: false,
            message: format!("dashboard not reachable: {e}"),
            registered: false,
            ms,
        },
    }
}

/// Ask the dashboard who it knows, so the tray can tell the difference between
/// "not reachable" and "not configured". Unauthenticated endpoint.
pub fn probe(cfg: &Config) -> Result<(String, u128), String> {
    let started = std::time::Instant::now();
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout(Duration::from_secs(4))
        .build();
    let url = format!("{}/api/dashboard", cfg.dashboard);
    match agent.get(&url).call() {
        Ok(resp) => {
            let body: Value = resp.into_json().unwrap_or(Value::Null);
            let version = body
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            Ok((version, started.elapsed().as_millis()))
        }
        Err(e) => Err(format!("{e}")),
    }
}
