//! Tray icon (the default for release builds). The server runs on a background thread; this
//! (main) thread owns the icon, pumps its Win32 messages and handles the menu between them.
//!
//! Menu: open the simulator, screen orientation, connect Claude Code (settings.json hooks),
//! open config.toml, open the folder, start at logon (HKCU Run key), quit. Left click opens the simulator, in a
//! window of its own (see simwin); the browser only when WebView2 is missing.
//! On start, if Claude Code isn't connected yet, ask once (a "No" is remembered in data\).

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO,
    MESSAGEBOX_STYLE, MSG, MessageBoxW, TranslateMessage,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "cc-monitor";
const ICON_SIZE: u32 = 32;
/// Set by the tray click handler (or `request_open`), acted on by the message loop.
static OPEN_SIM: AtomicBool = AtomicBool::new(false);
/// The thread running the tray message loop; 0 when there is no tray.
static TRAY_THREAD: AtomicU32 = AtomicU32::new(0);

/// From any thread: have the tray thread show the simulator window. False without a tray.
pub fn request_open() -> bool {
    let tid = TRAY_THREAD.load(Ordering::SeqCst);
    if tid == 0 {
        return false;
    }
    OPEN_SIM.store(true, Ordering::SeqCst);
    // Any message wakes GetMessageW; the loop then sees the flag.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(tid, windows_sys::Win32::UI::WindowsAndMessaging::WM_APP, 0, 0) != 0 }
}

pub fn run(port: u16, serve: impl FnOnce() -> Result<(), String> + Send + 'static) -> Result<(), Box<dyn std::error::Error>> {
    TRAY_THREAD.store(unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }, Ordering::SeqCst);
    // Crisp message boxes and simulator window on scaled displays.
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    std::thread::Builder::new().name("server".into()).spawn(move || {
        let code = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(serve)) {
            Ok(Ok(())) => 0,
            Ok(Err(e)) => {
                crate::log::line(&format!("start failed: {e}"));
                message_box(&format!("cc-monitor 没能启动：
{e}"), MB_ICONERROR);
                1
            }
            Err(_) => {
                // Don't leave a tray icon behind a dead server.
                message_box(
                    &format!("cc-monitor 出错停止了，请重新打开。
详情在：
{}", crate::log::path().display()),
                    MB_ICONERROR,
                );
                1
            }
        };
        std::process::exit(code);
    })?;

    let url = format!("http://127.0.0.1:{port}/");
    let open = MenuItem::new("打开模拟器", true, None);
    // How the device stands; takes effect at once (see config::ROTATIONS).
    let current = crate::config::rotation();
    let turns: Vec<(u16, CheckMenuItem)> = crate::config::ROTATIONS
        .iter()
        .map(|&(r, label)| (r, CheckMenuItem::new(label, true, r == current, None)))
        .collect();
    let orient = Submenu::new("屏幕方向", true);
    for (_, item) in &turns {
        orient.append(item)?;
    }
    let connect = CheckMenuItem::new("接入 Claude Code", true, crate::setup::connected(), None);
    let config = MenuItem::new("打开设置文件", true, None);
    let folder = MenuItem::new("打开所在文件夹", true, None);
    let autostart = CheckMenuItem::new("开机启动", true, autostart_enabled(), None);
    let quit = MenuItem::new("退出", true, None);
    let menu = Menu::new();
    let sep = PredefinedMenuItem::separator();
    let sep2 = PredefinedMenuItem::separator();
    menu.append_items(&[&open, &orient, &sep, &connect, &config, &folder, &autostart, &sep2, &quit])?;
    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(format!("cc-monitor  {url}"))
        .with_icon(icon()?)
        .build()?;

    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            OPEN_SIM.store(true, Ordering::SeqCst);
        }
    }));

    // First start: offer to connect Claude Code (once; "No" is remembered).
    let declined = crate::config::data_dir().join("no-connect");
    if !crate::setup::connected() && !declined.exists() {
        if ask(&crate::setup::describe_connect()) {
            report(crate::setup::connect(), "已接入 Claude Code。");
        } else {
            let _ = std::fs::write(&declined, "");
        }
        connect.set_checked(crate::setup::connected());
    }

    // `--sim`: open the simulator window right away.
    if std::env::args().any(|a| a == "--sim") {
        open_simulator(&url);
    }
    let events = MenuEvent::receiver();
    // The simulator page can turn the screen too: keep the check marks in step. Hovering the
    // tray icon sends messages, so they are right before the menu opens.
    let mut shown_rot = current;
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if OPEN_SIM.swap(false, Ordering::SeqCst) {
                open_simulator(&url);
            }
            if crate::config::rotation() != shown_rot {
                shown_rot = crate::config::rotation();
                for (v, item) in &turns {
                    item.set_checked(*v == shown_rot);
                }
            }
            while let Ok(e) = events.try_recv() {
                if let Some(&(r, _)) = turns.iter().find(|(_, item)| e.id == *item.id()) {
                    if let Err(err) = crate::config::set_rotation(r) {
                        message_box(&format!("方向已切换，但没能写进设置文件：{err}"), MB_ICONERROR);
                    }
                    for (v, item) in &turns {
                        item.set_checked(*v == crate::config::rotation());
                    }
                } else if e.id == open.id() {
                    open_simulator(&url);
                } else if e.id == connect.id() {
                    if crate::setup::connected() {
                        if ask("从 Claude Code 的 settings.json 里删掉 cc-monitor 的 hook 和状态栏？
（修改前会备份）") {
                            report(crate::setup::disconnect(), "已断开，Claude Code 不再通知 cc-monitor。");
                        }
                    } else if ask(&crate::setup::describe_connect()) {
                        report(crate::setup::connect(), "已接入 Claude Code。");
                    }
                    // The check mark flips by itself on click; put it back to the truth.
                    connect.set_checked(crate::setup::connected());
                } else if e.id == config.id() {
                    let _ = crate::config::get(); // make sure it exists
                    // .toml usually has no associated program; Notepad is always there.
                    spawn_hidden("notepad.exe", &crate::config::path().display().to_string());
                } else if e.id == folder.id() {
                    spawn_hidden("explorer.exe", &crate::config::exe_dir().display().to_string());
                } else if e.id == autostart.id() {
                    set_autostart(!autostart_enabled());
                    autostart.set_checked(autostart_enabled());
                } else if e.id == quit.id() {
                    std::process::exit(0);
                }
            }
        }
    }
    Ok(())
}

fn ask(text: &str) -> bool {
    message_box(text, MB_YESNO | MB_ICONQUESTION) == IDYES
}

fn report(r: Result<std::path::PathBuf, String>, ok: &str) {
    match r {
        Ok(backup) if backup.as_os_str().is_empty() => message_box(ok, MB_ICONINFORMATION),
        Ok(backup) => message_box(&format!("{ok}

原设置备份在：
{}", backup.display()), MB_ICONINFORMATION),
        Err(e) => message_box(&format!("没改成：{e}"), MB_ICONERROR),
    };
}

fn icon() -> Result<Icon, tray_icon::BadIcon> {
    Icon::from_rgba(icon_rgba(), ICON_SIZE, ICON_SIZE)
}

/// The simulator window; the browser if it can't be made (no WebView2 runtime).
fn open_simulator(url: &str) {
    if let Err(e) = crate::simwin::show(url, &icon_rgba(), ICON_SIZE as i32) {
        crate::log::line(&format!("simulator window failed, using the browser: {e}"));
        open_url(url);
    }
}

/// 32×32 picture of the device: black bezel, white screen with the dark spine and three lines.
fn icon_rgba() -> Vec<u8> {
    const N: u32 = ICON_SIZE;
    let mut px = vec![0u8; (N * N * 4) as usize];
    for y in 0..N {
        for x in 0..N {
            // Rounded corners on the 1..31 square.
            let (dx, dy) = (x.min(N - 1 - x), y.min(N - 1 - y));
            let corner = dx < 4 && dy < 4 && (4 - dx) * (4 - dx) + (4 - dy) * (4 - dy) > 18;
            if dx < 1 || dy < 1 || corner {
                continue; // transparent
            }
            let screen = (4..28).contains(&x) && (6..26).contains(&y);
            let spine = (4..12).contains(&x);
            let line = (14..26).contains(&x) && matches!(y, 9 | 10 | 14 | 15 | 19 | 20);
            let white = screen && !spine && !line;
            let v = if white { 255 } else { 0 };
            let i = ((y * N + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    px
}

fn spawn_hidden(exe: &str, arg: &str) {
    let _ = std::process::Command::new(exe).arg(arg).spawn();
}

/// Opens a URL in the default browser.
pub fn open_url(url: &str) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn();
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn autostart_enabled() -> bool {
    let (key, value) = (wide(RUN_KEY), wide(RUN_VALUE));
    let mut len = 0u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut len)
    };
    r == 0
}

/// Starts this exe, with the arguments it was started with, at logon.
fn set_autostart(on: bool) {
    let (key, value) = (wide(RUN_KEY), wide(RUN_VALUE));
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return };
            let mut cmd = format!("\"{}\"", exe.display());
            for a in std::env::args().skip(1) {
                cmd += &if a.contains(' ') { format!(" \"{a}\"") } else { format!(" {a}") };
            }
            let data = wide(&cmd);
            RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32);
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr());
        }
    }
}

fn message_box(text: &str, style: MESSAGEBOX_STYLE) -> i32 {
    let (text, title) = (wide(text), wide("cc-monitor"));
    let style = if style & MB_YESNO != 0 { style } else { style | MB_OK };
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) }
}
