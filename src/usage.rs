//! Plan usage poller: runs a tiny headless `claude -p` request and reads the
//! `rate_limit_event` from its stream-json output.
//!
//! - no window (CREATE_NO_WINDOW), killed if the monitor exits
//! - `--no-session-persistence`: leaves no transcript, so it never shows up in session history
//! - runs in `internal_dir()`: the monitor drops hook events from there, so it never shows on screen
//! - minimal system prompt, no tools, no MCP: ~1.4k Haiku tokens per poll
use crate::App;
use chrono::{DateTime, Local};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const ACTIVE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const IDLE_INTERVAL: Duration = Duration::from_secs(30 * 60);

pub fn spawn(app: Arc<App>, claude: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_poll: Option<DateTime<Local>> = None;
        loop {
            let now = Local::now();
            if due(&app, last_poll, now) {
                last_poll = Some(now);
                match poll(&claude).await {
                    Ok(v) => {
                        let c = app.state.lock().unwrap_or_else(|e| e.into_inner()).apply_statusline(&v, Local::now());
                        app.mark(c);
                    }
                    Err(e) => eprintln!("usage: 查询失败 {e}"),
                }
                // Plan or account may change after a re-login; cheap to re-read with each poll.
                let account = crate::state::Account::load();
                let mut st = app.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.account != account {
                    st.account = account;
                    drop(st);
                    app.mark(crate::state::Change::Normal);
                }
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    })
}

fn due(app: &App, last: Option<DateTime<Local>>, now: DateTime<Local>) -> bool {
    let Some(last) = last else { return true };
    let since = (now - last).to_std().unwrap_or_default();
    let st = app.state.lock().unwrap_or_else(|e| e.into_inner());
    let active = st.last_activity.is_some_and(|t| t > last);
    let window_rolled = [st.usage.five_hour, st.usage.seven_day]
        .iter()
        .flatten()
        .filter_map(|w| w.resets_at)
        .any(|r| r > last && r <= now);
    window_rolled || since >= IDLE_INTERVAL || (active && since >= ACTIVE_INTERVAL)
}

/// Working directory of the internal `claude -p`; registry entries there are ours, not the user's.
pub fn internal_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join("cc-monitor-usage");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn is_internal_cwd(cwd: &str) -> bool {
    let norm = |p: &str| p.trim_end_matches(['/', '\\']).replace('/', "\\").to_lowercase();
    norm(cwd) == norm(&internal_dir().to_string_lossy())
}

/// Returns statusLine-shaped JSON: {"rate_limits": {"five_hour": {...}, "seven_day": {...}}}.
async fn poll(claude: &str) -> Result<Value, String> {
    let mut cmd = tokio::process::Command::new(claude);
    cmd.args([
        "-p",
        "ok",
        "--model",
        "haiku",
        "--system-prompt",
        "Reply with: ok",
        "--tools",
        "",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--output-format",
        "stream-json",
        "--verbose",
    ])
    .env_remove("CLAUDECODE")
    .current_dir(internal_dir())
    .stdin(std::process::Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let out = tokio::time::timeout(Duration::from_secs(90), cmd.output())
        .await
        .map_err(|_| "超时".to_string())?
        .map_err(|e| format!("无法启动 {claude}: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    parse(&text).ok_or_else(|| {
        let err = String::from_utf8_lossy(&out.stderr);
        format!("输出里没有 rate_limit_event（退出码 {:?}）{}", out.status.code(), err.trim())
    })
}

fn parse(stream: &str) -> Option<Value> {
    let info = stream
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("type").and_then(Value::as_str) == Some("rate_limit_event"))
        .last()?;
    let windows = info.pointer("/rate_limit_info/unifiedWindows")?;
    let conv = |k: &str| {
        let w = windows.get(k)?;
        Some(json!({
            "used_percentage": w.get("utilization")?.as_f64()? * 100.0,
            "resets_at": w.get("resetsAt").and_then(Value::as_i64),
        }))
    };
    let mut rl = serde_json::Map::new();
    for k in ["five_hour", "seven_day"] {
        if let Some(w) = conv(k) {
            rl.insert(k.into(), w);
        }
    }
    (!rl.is_empty()).then(|| json!({ "rate_limits": rl }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_rate_limit_event() {
        let s = r#"{"type":"system","subtype":"init"}
{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{"five_hour":{"utilization":0.47,"resetsAt":1796793000,"status":"allowed"},"seven_day":{"utilization":0.23,"resetsAt":1797184800,"status":"allowed"}}}}
{"type":"result","subtype":"success"}"#;
        let v = super::parse(s).unwrap();
        assert_eq!(v["rate_limits"]["five_hour"]["used_percentage"].as_f64().unwrap().round(), 47.0);
        assert_eq!(v["rate_limits"]["seven_day"]["resets_at"], 1797184800);
        assert!(super::parse("{\"type\":\"result\"}").is_none());
    }

    #[test]
    fn recognises_internal_dir() {
        let d = super::internal_dir().to_string_lossy().to_string();
        assert!(super::is_internal_cwd(&d));
        assert!(super::is_internal_cwd(&(d.to_uppercase() + "\\")));
        assert!(!super::is_internal_cwd("C:\\Users\\user\\source\\repos\\zectrix-note4"));
    }
}
