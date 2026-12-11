//! The simulator page in a window of its own (WebView2, through wry) instead of a browser tab.
//!
//! One window at a time: opening it again brings the existing one to the front. Closing it
//! destroys the page as well. A hidden page would keep polling the screen, and the server
//! takes a recent poll as "someone is watching", so it would hold every permission request
//! for a device nobody looks at.
//!
//! The window's position and size are kept in data\simwin.txt and restored next time.
//!
//! Everything here runs on the tray (main) thread, whose message loop also serves WebView2.

use raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle};
use std::cell::RefCell;
use std::num::NonZeroIsize;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CS_HREDRAW, CS_VREDRAW, CreateIcon, CreateWindowExW, DefWindowProcW, DestroyWindow,
    GetWindowPlacement, HICON, IDC_ARROW, IsIconic, LoadCursorW, RegisterClassExW, SPI_GETWORKAREA, SW_HIDE, SW_RESTORE,
    SW_SHOWNORMAL, SetForegroundWindow, SetWindowPlacement, ShowWindow, SystemParametersInfoW, WINDOWPLACEMENT, WM_CLOSE,
    WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};

const CLASS: &str = "cc-monitor-simulator";
const TITLE: &str = "cc-monitor 模拟器";
/// Page size in CSS pixels that shows the 2x screen, the keys and the hints without
/// scrolling. The page scales the screen down when the window is smaller.
const PAGE: (i32, i32) = (900, 780);

thread_local! {
    static OPEN: RefCell<Option<(HWND, wry::WebView)>> = const { RefCell::new(None) };
}

/// Show the simulator window, creating it if it isn't open.
pub fn show(url: &str, icon_rgba: &[u8], icon_size: i32) -> Result<(), String> {
    if let Some(h) = OPEN.with_borrow(|o| o.as_ref().map(|(h, _)| *h)) {
        unsafe {
            if IsIconic(h) != 0 {
                ShowWindow(h, SW_RESTORE);
            }
            SetForegroundWindow(h);
        }
        return Ok(());
    }
    let hwnd = unsafe { create(icon_rgba, icon_size)? };
    unsafe {
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);
    }
    // The WebView2 profile (cache, the microphone permission) stays in the portable folder.
    let mut ctx = wry::WebContext::new(Some(crate::config::data_dir().join("webview2")));
    let built = wry::WebViewBuilder::new_with_web_context(&mut ctx)
        .with_url(url)
        // Push-to-talk records from the microphone: don't ask each time.
        .with_permission_handler(|k| match k {
            wry::PermissionKind::Microphone => wry::PermissionResponse::Allow,
            _ => wry::PermissionResponse::Default,
        })
        .build(&Win(hwnd));
    match built {
        Ok(wv) => {
            OPEN.with_borrow_mut(|o| *o = Some((hwnd, wv)));
            Ok(())
        }
        Err(e) => {
            unsafe { DestroyWindow(hwnd) };
            Err(e.to_string())
        }
    }
}

unsafe fn create(icon_rgba: &[u8], n: i32) -> Result<HWND, String> {
    unsafe {
        let inst = GetModuleHandleW(null());
        let class = wide(CLASS);
        let icon = make_icon(icon_rgba, n);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: inst,
            hIcon: icon,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: icon,
        };
        RegisterClassExW(&wc); // fails harmlessly when already registered

        // The page at the system DPI, centred, never larger than the work area.
        let dpi = GetDpiForSystem() as i32;
        let mut r = RECT { left: 0, top: 0, right: PAGE.0 * dpi / 96, bottom: PAGE.1 * dpi / 96 };
        AdjustWindowRectEx(&mut r, WS_OVERLAPPEDWINDOW, 0, 0);
        let mut work = RECT { left: 0, top: 0, right: 1280, bottom: 1024 };
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
        let (ww, wh) = (work.right - work.left, work.bottom - work.top);
        let (w, h) = ((r.right - r.left).min(ww), (r.bottom - r.top).min(wh));
        let title = wide(TITLE);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            work.left + (ww - w) / 2,
            work.top + (wh - h) / 2,
            w,
            h,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        if hwnd.is_null() {
            return Err("没能创建窗口".into());
        }
        // Where the user left it last time, if that is still on a screen.
        if let Some(r) = load_rect().filter(|r| !MonitorFromRect(r, MONITOR_DEFAULTTONULL).is_null()) {
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut wp) != 0 {
                wp.rcNormalPosition = r;
                wp.showCmd = SW_HIDE as u32;
                SetWindowPlacement(hwnd, &wp);
            }
        }
        Ok(hwnd)
    }
}

fn rect_path() -> std::path::PathBuf {
    crate::config::data_dir().join("simwin.txt")
}

/// Saved normal (not minimised or maximised) position: "left top right bottom".
fn load_rect() -> Option<RECT> {
    let s = std::fs::read_to_string(rect_path()).ok()?;
    let v: Vec<i32> = s.split_whitespace().filter_map(|x| x.parse().ok()).collect();
    match v[..] {
        [left, top, right, bottom] if right - left >= 200 && bottom - top >= 150 => Some(RECT { left, top, right, bottom }),
        _ => None,
    }
}

unsafe fn save_rect(hwnd: HWND) {
    let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
    if unsafe { GetWindowPlacement(hwnd, &mut wp) } != 0 {
        let r = wp.rcNormalPosition;
        let _ = std::fs::write(rect_path(), format!("{} {} {} {}", r.left, r.top, r.right, r.bottom));
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_CLOSE {
            save_rect(hwnd);
            // Page first, then its window.
            let page = OPEN.try_with(|o| o.try_borrow_mut().ok().and_then(|mut o| o.take())).ok().flatten();
            drop(page);
            DestroyWindow(hwnd);
            return 0;
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}

/// HICON from the tray icon's RGBA pixels (alpha carries the shape; the AND mask is unused).
unsafe fn make_icon(rgba: &[u8], n: i32) -> HICON {
    let bgra: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
    let mask = vec![0u8; (n * n / 8) as usize];
    unsafe { CreateIcon(GetModuleHandleW(null()), n, n, 1, 32, mask.as_ptr(), bgra.as_ptr()) }
}

struct Win(HWND);

impl HasWindowHandle for Win {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let mut h = Win32WindowHandle::new(NonZeroIsize::new(self.0 as isize).ok_or(HandleError::Unavailable)?);
        h.hinstance = NonZeroIsize::new(unsafe { GetModuleHandleW(null()) } as isize);
        // SAFETY: the window outlives the builder call that borrows this handle.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(h)) })
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
