//! Post a message into a running Claude Code session through its cross-session inbox
//! (https://code.claude.com/docs/en/cross-session-messaging). On Windows the inbox is a named
//! pipe and the first line must authenticate; the second line is the message:
//!
//!   {"type":"auth","token":"<peerToken>"}
//!   {"type":"user","message":{"role":"user","content":"..."}}
//!
//! The receiving Claude sees it as a message from another session, not as typed by the user.
//! The token comes from the session's `.key` file and is never logged.
use crate::registry;
use serde_json::json;
use std::io::Write;

pub async fn send(session_id: &str, text: &str) -> Result<(), String> {
    let entry = registry::scan()
        .into_iter()
        .find(|e| e.session_id == session_id)
        .ok_or("这个会话已经关闭")?;
    let socket = entry.socket.ok_or("这个会话不接收消息（Claude Code 版本太旧？）")?;
    let token = registry::peer_token(entry.pid).ok_or("读不到这个会话的令牌")?;
    let payload = format!(
        "{}\n{}\n",
        json!({"type": "auth", "token": token}),
        json!({"type": "user", "message": {"role": "user", "content": text}})
    );
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&socket)
            .map_err(|e| format!("连不上会话：{e}"))?;
        pipe.write_all(payload.as_bytes()).map_err(|e| format!("发送失败：{e}"))?;
        pipe.flush().map_err(|e| format!("发送失败：{e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}
