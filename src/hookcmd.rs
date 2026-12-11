//! `cc-monitor hook` / `cc-monitor statusline`: what Claude Code runs (see `setup.rs`).
//! Reads the event JSON on stdin and forwards it to the running monitor over plain HTTP.
//! Never fails loudly: if the monitor isn't running, Claude carries on as if nothing happened.
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub fn run(mode: &str, port: u16) {
    let mut raw = Vec::new();
    if std::io::stdin().read_to_end(&mut raw).is_err() {
        return;
    }
    // PermissionRequest is synchronous: the monitor may hold it (30 s, longer while keys are
    // being pressed, at most 10 min) while the device shows the request, and answers with the
    // hook's decision JSON, or nothing.
    let permission = mode == "hook"
        && serde_json::from_slice::<serde_json::Value>(&raw)
            .is_ok_and(|v| v.get("hook_event_name").and_then(|n| n.as_str()) == Some("PermissionRequest"));
    let (path, timeout) = match (mode, permission) {
        ("statusline", _) => ("statusline", 1),
        (_, true) => ("permission", crate::PERM_MAX.as_secs() + 5),
        _ => ("hook", 1),
    };
    let Ok(reply) = post(port, path, &raw, Duration::from_secs(timeout)) else { return };
    let reply = reply.trim();
    if !reply.is_empty() && path != "hook" {
        let mut out = std::io::stdout();
        let _ = out.write_all(reply.as_bytes());
        let _ = out.write_all(b"\n");
    }
}

/// Started again while running (e.g. the exe double-clicked): ask the running cc-monitor on
/// this port to show its simulator window. True if one answered, so this start can end.
/// Anything else on the port (another program, an older cc-monitor) answers otherwise.
pub fn show_running(port: u16) -> bool {
    // Let the running instance bring its window to the front (this process has the user's click).
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(windows_sys::Win32::UI::WindowsAndMessaging::ASFW_ANY);
    }
    post(port, "show", b"", Duration::from_secs(2)).is_ok_and(|b| b == SHOW_REPLY)
}

/// What a running cc-monitor answers to `POST /show`.
pub const SHOW_REPLY: &str = "cc-monitor";

fn post(port: u16, path: &str, body: &[u8], timeout: Duration) -> std::io::Result<String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(300))?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(Duration::from_secs(2)))?;
    let head = format!(
        "POST /{path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let Some((status, rest)) = text.split_once("\r\n") else { return Ok(String::new()) };
    if !status.contains(" 200 ") {
        return Ok(String::new());
    }
    Ok(rest.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}
