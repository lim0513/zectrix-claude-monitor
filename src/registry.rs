//! Live-session registry that Claude Code keeps in `~/.claude/sessions/<pid>.json`.
//!
//! The file format is internal and undocumented, so everything here is best effort:
//! unreadable files are skipped and a missing directory just means "nothing to restore".
//! Entries from other machines or dead (or reused) PIDs are ignored.
use chrono::{DateTime, Local, TimeZone};
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct Entry {
    pub pid: u32,
    pub session_id: String,
    pub cwd: String,
    /// "busy" / "idle" as written by Claude Code.
    pub status: String,
    pub status_since: Option<DateTime<Local>>,
    /// The session's inbox for cross-session messages (a named pipe on Windows).
    pub socket: Option<String>,
}

fn dir() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(std::path::Path::new(&home).join(".claude").join("sessions"))
}

/// The token that authenticates a message to this session's inbox: `peerToken` in the
/// `<pid>.<hash>.key` file next to the session's registry entry. Never log it.
pub fn peer_token(pid: u32) -> Option<String> {
    let prefix = format!("{pid}.");
    std::fs::read_dir(dir()?)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with(&prefix) && n.ends_with(".key")
        })
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| serde_json::from_str::<Value>(&t).ok())
        .find_map(|v| v.get("peerToken").and_then(Value::as_str).map(str::to_string))
}

pub fn scan() -> Vec<Entry> {
    let Some(dir) = dir() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let host = std::env::var("COMPUTERNAME").unwrap_or_default().to_lowercase();
    rd.filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| serde_json::from_str::<Value>(&t).ok())
        .filter_map(|v| parse(&v, &host))
        .collect()
}

fn parse(v: &Value, host: &str) -> Option<Entry> {
    let s = |k: &str| v.get(k).and_then(Value::as_str);
    if s("kind")? != "interactive" {
        return None;
    }
    // e.g. "win32:laptop-limt14"; skip entries synced from other machines.
    if let Some(dom) = s("pidDomain") {
        if !host.is_empty() && dom.rsplit(':').next()?.to_lowercase() != host {
            return None;
        }
    }
    // The monitor's own usage query (see usage.rs) is not a user session.
    let cwd = s("cwd").unwrap_or_default();
    if crate::usage::is_internal_cwd(cwd) || crate::assistant::is_internal_cwd(cwd) {
        return None;
    }
    let pid = u32::try_from(v.get("pid")?.as_u64()?).ok()?;
    let proc_start = s("procStart").and_then(|p| p.parse::<u64>().ok());
    if !alive(pid, proc_start) {
        return None;
    }
    let ms = |k: &str| v.get(k).and_then(Value::as_i64).and_then(|t| Local.timestamp_millis_opt(t).single());
    Some(Entry {
        pid,
        session_id: s("sessionId")?.to_string(),
        cwd: s("cwd").unwrap_or_default().to_string(),
        status: s("status").unwrap_or("idle").to_string(),
        status_since: ms("statusUpdatedAt").or_else(|| ms("updatedAt")).or_else(|| ms("startedAt")),
        socket: s("messagingSocketPath").map(str::to_string),
    })
}

/// Process exists and (when known) started at `proc_start` (FILETIME), so a reused PID doesn't count.
#[cfg(windows)]
fn alive(pid: u32, proc_start: Option<u64>) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0;
        CloseHandle(h);
        if !ok {
            return false;
        }
        // A process that has exited but still has open handles reports an exit time.
        if e.dwLowDateTime != 0 || e.dwHighDateTime != 0 {
            return false;
        }
        let created = (u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime);
        proc_start.is_none_or(|p| p == created)
    }
}

#[cfg(not(windows))]
fn alive(_pid: u32, _proc_start: Option<u64>) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn filters_other_hosts_and_dead_processes() {
        let me = std::process::id();
        let base = json!({"pid": me, "sessionId": "s1", "cwd": "C:\\x", "kind": "interactive",
                          "status": "busy", "pidDomain": "win32:this-host", "statusUpdatedAt": 1796792984506i64});
        assert!(parse(&base, "this-host").is_some());
        assert!(parse(&base, "other-host").is_none());
        let mut headless = base.clone();
        headless["kind"] = json!("headless");
        assert!(parse(&headless, "this-host").is_none());
        let mut reused = base.clone();
        reused["procStart"] = json!("1");
        assert!(parse(&reused, "this-host").is_none());
    }
}
