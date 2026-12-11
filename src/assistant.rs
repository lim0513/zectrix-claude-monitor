//! Voice assistant for the list page: a background Claude (headless `claude -p`) that can open
//! projects in VS Code and look around the projects folder. It is not a user session:
//! it runs in its own directory (its hook events are dropped by cwd, see `is_internal_cwd`),
//! and keeps one conversation going via `--resume`.
//!
//! Tools: Read / Glob / Grep only. To open a project it ends its reply with `OPEN: <path>`
//! and cc-monitor runs `code` itself, with a clean environment: a `code` started from inside
//! Claude passes Claude's per-session environment on to the new VS Code window, and the
//! Claude Code in that window then inherits it.
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

/// Voice target id that means "the assistant" rather than a session.
pub const ID: &str = "@assistant";

fn projects_root() -> PathBuf {
    PathBuf::from(&crate::config::get().projects)
}

pub fn dir() -> PathBuf {
    let d = crate::config::data_dir().join("assistant");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn is_internal_cwd(cwd: &str) -> bool {
    let norm = |p: &str| p.trim_end_matches(['/', '\\']).replace('/', "\\").to_lowercase();
    norm(cwd) == norm(&dir().to_string_lossy())
}

fn system_prompt() -> String {
    format!(
        "你是桌面墨水屏设备上的语音助手，用户按住按键说话，文字来自语音识别，可能有同音错字，请按意思理解。\n\
         用户的工程都在 {root} 下，每个子目录是一个工程。\n\
         你能做的：在 VS Code 里打开工程或文件，查找、读取工程里的文件来回答问题。\n\
         要打开时，在回答最后单独写一行：OPEN: <完整路径>（要打开几个就写几行），程序会替你打开，你只需说“正在打开 xxx”。\n\
         不能修改文件、不能运行命令；用户要求做不到的事时，直接说明做不到。\n\
         工程名可能说得不准，先列出 {root} 的子目录找最接近的；有多个候选时列出来让用户选，不要乱猜。\n\
         回答用简体中文，简短（三句以内），不用 Markdown，会显示在 400x300 的小屏上。",
        root = projects_root().display()
    )
}

/// Ask the assistant; returns its reply text (after opening anything it asked to open).
pub async fn ask(claude: &str, text: &str) -> Result<String, String> {
    let session_file = dir().join("session.txt");
    let resume = std::fs::read_to_string(&session_file).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let r = run(claude, text, resume.as_deref()).await;
    // The saved conversation may be gone (cleaned up, other machine): start a new one.
    let (reply, session) = match (r, resume.is_some()) {
        (Err(_), true) => run(claude, text, None).await?,
        (r, _) => r?,
    };
    if let Some(s) = session {
        let _ = std::fs::write(&session_file, s);
    }
    let (mut text, paths) = split_open(&reply);
    for p in paths {
        if let Err(e) = open_in_vscode(&p) {
            text.push_str(&format!("\n（打开 {p} 失败：{e}）"));
        }
    }
    Ok(text)
}

/// Separates `OPEN: <path>` lines from the text to show.
fn split_open(reply: &str) -> (String, Vec<String>) {
    let mut paths = Vec::new();
    let mut lines = Vec::new();
    for l in reply.lines() {
        let t = l.trim();
        match t.strip_prefix("OPEN:").or_else(|| t.strip_prefix("OPEN：")) {
            Some(p) => paths.push(p.trim().trim_matches(['"', '`', '“', '”']).to_string()),
            None => lines.push(l),
        }
    }
    (lines.join("\n").trim().to_string(), paths)
}

/// Variables Claude Code (or cc-monitor) sets for one session; a VS Code window must not
/// inherit them, or the Claude Code inside it takes them over.
fn session_env(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    n == "CLAUDECODE"
        || n.starts_with("CC_MONITOR")
        || matches!(n.as_str(), "CLAUDE_CODE_ENTRYPOINT" | "CLAUDE_CODE_SSE_PORT" | "CLAUDE_CODE_SESSION_ID")
        || (n.starts_with("CLAUDE") && n.contains("TOKEN"))
}

/// `code <path>` with a clean environment. Only existing absolute paths without quotes.
fn open_in_vscode(path: &str) -> Result<(), String> {
    let p = std::path::Path::new(path);
    if path.contains('"') || !p.is_absolute() || !p.exists() {
        return Err("路径不存在".into());
    }
    let mut cmd = std::process::Command::new("cmd");
    for (k, _) in std::env::vars_os() {
        if session_env(&k.to_string_lossy()) {
            cmd.env_remove(k);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // `code` is code.cmd, so it goes through cmd; quote the path for cmd ourselves.
        cmd.raw_arg(format!("/d /c code \"{path}\"")).creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

async fn run(claude: &str, text: &str, resume: Option<&str>) -> Result<(String, Option<String>), String> {
    let root = projects_root();
    let mut cmd = tokio::process::Command::new(claude);
    cmd.args(["-p", text, "--model", "sonnet", "--output-format", "json", "--strict-mcp-config"])
        .args(["--append-system-prompt", &system_prompt()])
        .args(["--tools", "Read,Glob,Grep"])
        .args(["--allowedTools", "Read", "Glob", "Grep"])
        .arg("--add-dir")
        .arg(&root);
    if let Some(id) = resume {
        cmd.args(["--resume", id]);
    }
    cmd.env_remove("CLAUDECODE")
        .current_dir(dir())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = tokio::time::timeout(Duration::from_secs(180), cmd.output())
        .await
        .map_err(|_| "助手超时".to_string())?
        .map_err(|e| format!("无法启动 {claude}：{e}"))?;
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|_| "助手没有返回结果".to_string())?;
    let reply = v.get("result").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) || reply.is_empty() {
        return Err(if reply.is_empty() { "助手出错了".into() } else { reply });
    }
    let session = v.get("session_id").and_then(Value::as_str).map(str::to_string);
    Ok((reply, session))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_open_lines() {
        let (text, paths) = split_open("正在打开 weather-app。\nOPEN: C:\\src\\weather-app\n");
        assert_eq!(text, "正在打开 weather-app。");
        assert_eq!(paths, vec![r"C:\src\weather-app".to_string()]);
        assert!(session_env("CLAUDECODE") && session_env("CC_MONITOR_INTERNAL"));
        assert!(session_env("CLAUDE_CODE_MESSAGING_TOKEN"));
        assert!(!session_env("CLAUDE_CONFIG_DIR") && !session_env("PATH"));
    }
}
