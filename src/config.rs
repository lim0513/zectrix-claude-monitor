//! Portable layout: everything lives next to the exe.
//!
//!   cc-monitor.exe
//!   config.toml      settings (written with defaults on first start)
//!   data\            the assistant's conversation id
//!   whisper\         whisper-cli.exe, its DLLs and the ggml model
//!
//! Command-line flags override the file (`--device`, `--port`, `--claude`, `--rotation`).
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU16, Ordering};

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    /// Device IP; empty = simulator only.
    pub device: String,
    /// The device's own id, noted on first connect. Finds it again when its IP changes, and
    /// tells it apart from other Note 4s on the network.
    pub device_id: String,
    /// The assistant looks for projects here.
    pub projects: String,
    pub port: u16,
    pub claude: String,
    /// Where to fetch the speech model from first (empty: Hugging Face, then its China mirror).
    pub model_url: String,
    /// How the device stands, see `ROTATIONS`.
    pub rotation: u16,
}

/// The ways the device can stand. The panel's keys are on its right edge; the value is how
/// far the picture is turned onto the panel, clockwise.
pub const ROTATIONS: [(u16, &str); 4] =
    [(0, "横屏（按键在右）"), (180, "横屏（按键在左）"), (90, "竖屏（按键在上）"), (270, "竖屏（按键在下）")];

static ROTATION: AtomicU16 = AtomicU16::new(u16::MAX);

/// Current rotation: from config.toml, or as last picked in the tray menu.
pub fn rotation() -> u16 {
    match ROTATION.load(Ordering::SeqCst) {
        u16::MAX => {
            let r = valid_rotation(get().rotation);
            ROTATION.store(r, Ordering::SeqCst);
            r
        }
        r => r,
    }
}

fn valid_rotation(r: u16) -> u16 {
    if ROTATIONS.iter().any(|(v, _)| *v == r) { r } else { 0 }
}

/// Switch the rotation now and keep it in config.toml (its other lines untouched).
pub fn set_rotation(r: u16) -> Result<(), String> {
    let r = valid_rotation(r);
    ROTATION.store(r, Ordering::SeqCst);
    save_line("rotation", &format!("rotation = {r}"), ROTATION_COMMENT)
}

/// Keep the device address in config.toml (its other lines untouched).
pub fn set_device(target: &str) -> Result<(), String> {
    save_line("device", &format!("device = \"{target}\""), DEVICE_COMMENT)
}

/// Keep the device id in config.toml (empty: learn it on the next connect).
pub fn set_device_id(id: &str) -> Result<(), String> {
    save_line("device_id", &format!("device_id = \"{id}\""), DEVICE_ID_COMMENT)
}

/// A 12-digit device id (the SDK also takes one as a target).
pub fn is_device_id(t: &str) -> bool {
    t.len() == 12 && t.chars().all(|c| c.is_ascii_hexdigit())
}

fn save_line(key: &str, line: &str, comment: &str) -> Result<(), String> {
    let p = path();
    let text = std::fs::read_to_string(&p).unwrap_or_default();
    std::fs::write(&p, with_line(&text, key, line, comment)).map_err(|e| format!("{}：{e}", p.display()))
}

/// What the SDK takes as a target: IPv4, IPv4:port, or the 12-digit device id. Empty means
/// no device (simulator only).
pub fn valid_device(t: &str) -> bool {
    let t = t.trim();
    if t.is_empty() || t.parse::<std::net::SocketAddrV4>().is_ok() || t.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    is_device_id(t)
}

/// config.toml text with its `key = …` line replaced by `line` (added, after `comment`, when missing).
fn with_line(text: &str, key: &str, line: &str, comment: &str) -> String {
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| {
            let k = l.split('=').next().unwrap_or("").trim();
            if k == key && !found {
                found = true;
                line.to_string()
            } else {
                l.to_string()
            }
        })
        .collect();
    if !found {
        out.push(String::new());
        out.push(comment.into());
        out.push(line.to_string());
    }
    out.join("\n") + "\n"
}

const DEVICE_COMMENT: &str = "# 设备（ZECTRIX Note 4）的 IP 地址。留空就只开模拟器。模拟器窗口下方的“设备”一栏里也能改。";
const DEVICE_ID_COMMENT: &str = "# 设备 ID，第一次连上时自动记下。设备 IP 变了，会按这个 ID 在原来的网段里把它找回来；局域网里有好几台 Note 4 时，也只连这一台。换设备时清空。";
const ROTATION_COMMENT: &str = "# 设备怎么放：0 横屏按键在右，180 横屏按键在左，90 竖屏按键在上，270 竖屏按键在下。托盘菜单“屏幕方向”里也能切换。";

/// A device key as the app means it. Standing so that the panel's up key ends up below or to
/// the right of its down key, the two swap, so "up" (back, previous) stays up or left.
pub fn device_key(k: &'static str) -> &'static str {
    match (rotation(), k) {
        (180 | 270, "up") => "down",
        (180 | 270, "down") => "up",
        _ => k,
    }
}

impl Default for Config {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
        Config {
            device: String::new(),
            device_id: String::new(),
            projects: home.join("source").join("repos").display().to_string(),
            port: 47800,
            claude: "claude".into(),
            model_url: String::new(),
            rotation: 0,
        }
    }
}

/// Folder holding the exe (and, in a release, everything else).
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn data_dir() -> PathBuf {
    let d = exe_dir().join("data");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn path() -> PathBuf {
    exe_dir().join("config.toml")
}

/// Settings from config.toml next to the exe, with command-line overrides. Creates the file
/// with the defaults (and comments) the first time.
pub fn get() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let p = path();
        let mut c = match std::fs::read_to_string(&p) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                eprintln!("{} 有错误，用默认设置：{e}", p.display());
                Config::default()
            }),
            Err(_) => {
                let c = Config::default();
                let _ = std::fs::write(&p, template(&c));
                c
            }
        };
        if let Some(d) = crate::arg("--device") {
            c.device = d;
        }
        if let Some(p) = crate::arg("--port").and_then(|p| p.parse().ok()) {
            c.port = p;
        }
        if let Some(cl) = crate::arg("--claude") {
            c.claude = cl;
        }
        if let Some(r) = crate::arg("--rotation").and_then(|r| r.parse().ok()) {
            c.rotation = r;
        }
        c
    })
}

fn template(c: &Config) -> String {
    format!(
        "# cc-monitor 设置。改完在托盘图标上右键“退出”，再重新打开 cc-monitor.exe 生效。\n\
         \n\
         {device_comment}\n\
         device = \"\"\n\
         \n\
         {device_id_comment}\n\
         device_id = \"\"\n\
         \n\
         # 语音助手在这个目录下找工程，每个子目录算一个工程。\n\
         projects = '{projects}'\n\
         \n\
         # 本机端口。改了以后要在托盘菜单里重新“接入 Claude Code”。\n\
         port = {port}\n\
         \n\
         # claude 命令。不在 PATH 里时写完整路径。\n\
         claude = \"claude\"\n\
         \n\
         # 语音模型（ggml-large-v3-turbo-q5_0.bin）的下载地址。留空 = 先 Hugging Face，不行再用国内镜像 hf-mirror.com。\n\
         # 下载完会核对 SHA-256，别的来源也要是同一个文件。\n\
         model_url = \"\"\n\
         \n\
         {rotation_comment}\n\
         rotation = 0\n",
        rotation_comment = ROTATION_COMMENT,
        device_comment = DEVICE_COMMENT,
        device_id_comment = DEVICE_ID_COMMENT,
        port = c.port,
        projects = c.projects,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_round_trips() {
        let c = Config { projects: r"C:\Users\someone\source\repos".into(), ..Config::default() };
        let back: Config = toml::from_str(&template(&c)).unwrap();
        assert_eq!(back.projects, c.projects);
        assert_eq!(back.port, 47800);
        assert_eq!(back.device, "");
        assert_eq!(back.device_id, "");
        // Missing keys fall back to defaults.
        let partial: Config = toml::from_str("device = \"192.168.1.9\"").unwrap();
        assert_eq!((partial.device.as_str(), partial.port), ("192.168.1.9", 47800));
        assert_eq!(back.rotation, 0);
    }

    #[test]
    fn rotation_line_is_set_or_added() {
        let t = template(&Config::default());
        let turned = with_line(&t, "rotation", "rotation = 90", ROTATION_COMMENT);
        assert_eq!(toml::from_str::<Config>(&turned).unwrap().rotation, 90);
        assert_eq!(turned.lines().count(), t.lines().count(), "replaced in place");
        let old = "device = \"\"\nport = 47800\n";
        let added = with_line(old, "rotation", "rotation = 270", ROTATION_COMMENT);
        assert!(added.starts_with(old));
        assert_eq!(toml::from_str::<Config>(&added).unwrap().rotation, 270);
    }

    #[test]
    fn device_targets() {
        for ok in ["", "192.168.0.126", " 192.168.0.126 ", "192.168.0.126:32342", "a1b2c3d4e5f6"] {
            assert!(valid_device(ok), "{ok}");
        }
        for bad in ["192.168.0", "note4.local", "192.168.0.126\"\nx = 1", "A1:B2:C3:D4:E5:F6"] {
            assert!(!valid_device(bad), "{bad}");
        }
        let t = with_line(&template(&Config::default()), "device", "device = \"192.168.0.126\"", DEVICE_COMMENT);
        assert_eq!(toml::from_str::<Config>(&t).unwrap().device, "192.168.0.126");
    }
}
