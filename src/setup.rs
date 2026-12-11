//! Connect Claude Code to this exe: hooks (session state, permissions, questions) and, if the
//! user has none of their own, the status line. Edits `~/.claude/settings.json` after a backup.
//!
//! Our entries are recognised by "cc-monitor" in the command, so moving the folder and
//! connecting again replaces the old paths, and disconnecting removes exactly ours.
use serde_json::{Map, Value, json};
use std::path::PathBuf;

/// Events the monitor listens to. PermissionRequest waits for the device; the rest are async.
pub const EVENTS: [&str; 8] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Notification",
    "Stop",
    "SessionEnd",
];

pub fn settings_path() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
    PathBuf::from(home).join(".claude").join("settings.json")
}

/// `"C:/…/cc-monitor.exe" hook`: forward slashes and quotes work in both bash and cmd.
fn command(mode: &str) -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    format!("\"{}\" {mode}", exe.display().to_string().replace('\\', "/"))
}

fn ours(cmd: &str) -> bool {
    cmd.to_lowercase().contains("cc-monitor")
}

fn load() -> Result<Value, String> {
    match std::fs::read_to_string(settings_path()) {
        Ok(t) if t.trim().is_empty() => Ok(json!({})),
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("settings.json 不是有效的 JSON：{e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.to_string()),
    }
}

fn save(v: &Value) -> Result<PathBuf, String> {
    let p = settings_path();
    let mut backup = PathBuf::new();
    if p.exists() {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        backup = p.with_file_name(format!("settings.json.bak-cc-monitor-{stamp}"));
        std::fs::copy(&p, &backup).map_err(|e| format!("备份失败：{e}"))?;
    } else if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    std::fs::write(&p, text + "\n").map_err(|e| e.to_string())?;
    Ok(backup)
}

/// Removes our hook commands (dropping groups and events left empty) and our status line.
fn strip(v: &mut Value) {
    if let Some(hooks) = v.get_mut("hooks").and_then(Value::as_object_mut) {
        for groups in hooks.values_mut() {
            if let Some(groups) = groups.as_array_mut() {
                for g in groups.iter_mut() {
                    if let Some(list) = g.get_mut("hooks").and_then(Value::as_array_mut) {
                        list.retain(|h| !ours(h.get("command").and_then(Value::as_str).unwrap_or("")));
                    }
                }
                groups.retain(|g| g.get("hooks").and_then(Value::as_array).is_none_or(|l| !l.is_empty()));
            }
        }
        hooks.retain(|_, groups| groups.as_array().is_none_or(|g| !g.is_empty()));
        if hooks.is_empty() {
            v.as_object_mut().unwrap().remove("hooks");
        }
    }
    if v.pointer("/statusLine/command").and_then(Value::as_str).is_some_and(ours) {
        v.as_object_mut().unwrap().remove("statusLine");
    }
}

/// Whether settings.json has our hooks pointing at this exe.
/// Claude Code's limit for our PermissionRequest hook: the monitor's own wait plus a margin.
/// An older value in settings.json (45) counts as not connected, so the tray offers to update it.
pub const PERM_HOOK_TIMEOUT: u64 = 615;

pub fn connected() -> bool {
    let want = command("hook");
    let current = |e: &str, h: &Value| e != "PermissionRequest" || h.get("timeout").and_then(Value::as_u64) == Some(PERM_HOOK_TIMEOUT);
    load().is_ok_and(|v| {
        EVENTS.iter().all(|e| {
            v.pointer(&format!("/hooks/{e}")).and_then(Value::as_array).is_some_and(|groups| {
                groups.iter().any(|g| {
                    g.get("hooks").and_then(Value::as_array).is_some_and(|l| {
                        l.iter().any(|h| h.get("command").and_then(Value::as_str) == Some(want.as_str()) && current(e, h))
                    })
                })
            })
        })
    })
}

/// What `connect` will do, for the confirmation dialog.
pub fn describe_connect() -> String {
    let status = match load().ok().and_then(|v| v.pointer("/statusLine/command").and_then(Value::as_str).map(String::from)) {
        Some(c) if !ours(&c) => "你已经有自己的状态栏命令，保持不动（用量改由后台查询）。".to_string(),
        _ => "状态栏（statusLine）：交给 cc-monitor，用来读取用量。".to_string(),
    };
    format!(
        "将修改 {}：\n\n\
         · 加入 {} 个 hook：{}\n  命令：{}\n\
         · {status}\n\
         · 以前接入过的 cc-monitor 条目先删掉再加，其他设置不动。\n\
         · 修改前备份为同目录的 settings.json.bak-cc-monitor-日期。\n\n\
         已经打开的 Claude Code 会话需要重开才生效。继续吗？",
        settings_path().display(),
        EVENTS.len(),
        EVENTS.join("、"),
        command("hook"),
    )
}

pub fn connect() -> Result<PathBuf, String> {
    let mut v = load()?;
    if !v.is_object() {
        return Err("settings.json 的最外层不是对象".into());
    }
    strip(&mut v);
    let obj = v.as_object_mut().unwrap();
    let hooks = obj.entry("hooks").or_insert_with(|| Value::Object(Map::new()));
    let Some(hooks) = hooks.as_object_mut() else { return Err("settings.json 里的 hooks 不是对象".into()) };
    for e in EVENTS {
        let hook = if e == "PermissionRequest" {
            json!({"type": "command", "command": command("hook"), "timeout": PERM_HOOK_TIMEOUT})
        } else {
            json!({"type": "command", "command": command("hook"), "async": true})
        };
        let groups = hooks.entry(e).or_insert_with(|| json!([]));
        let Some(groups) = groups.as_array_mut() else { return Err(format!("hooks.{e} 不是数组")) };
        groups.push(json!({"hooks": [hook]}));
    }
    if !obj.contains_key("statusLine") {
        obj.insert("statusLine".into(), json!({"type": "command", "command": command("statusline")}));
    }
    save(&v)
}

pub fn disconnect() -> Result<PathBuf, String> {
    let mut v = load()?;
    strip(&mut v);
    save(&v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_keeps_other_hooks() {
        let mut v = json!({
            "model": "opus",
            "hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": "python C:/x/cc-monitor/probe/probe.py hook"}]},
                    {"hooks": [{"type": "command", "command": "notify-send done"}]}
                ],
                "SessionEnd": [{"hooks": [{"type": "command", "command": "\"D:/tools/cc-monitor.exe\" hook"}]}]
            },
            "statusLine": {"type": "command", "command": "\"D:/tools/cc-monitor.exe\" statusline"}
        });
        strip(&mut v);
        assert_eq!(
            v,
            json!({"model": "opus", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "notify-send done"}]}]}})
        );
    }
}
