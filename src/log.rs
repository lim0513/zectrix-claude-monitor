//! `data\cc-monitor.log`: start, hook events received, panics. Release builds have no console,
//! so this is where to look when the screen stops following Claude Code.
//! Kept small: over 1 MB it is renamed to `cc-monitor.log.old` and started afresh.
use std::io::Write;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

pub fn path() -> std::path::PathBuf {
    crate::config::data_dir().join("cc-monitor.log")
}

pub fn line(msg: &str) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = path();
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(&p, p.with_extension("log.old"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{} {msg}", chrono::Local::now().format("%m-%d %H:%M:%S%.3f"));
    }
    #[cfg(debug_assertions)]
    eprintln!("{msg}");
}

/// Panics go to the log (with the thread and location) as well as stderr.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        line(&format!("panic in {thread}: {info}"));
        default(info);
    }));
}
