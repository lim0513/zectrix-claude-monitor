//! cc-monitor: show Claude Code session status and plan usage on a ZECTRIX Note 4.
//!
//!   cc-monitor                 release: tray icon; debug: console (simulator at http://127.0.0.1:47800/)
//!   cc-monitor --demo          simulator with fake sessions
//!   cc-monitor --render <out.png> [--demo] [--keys down,ok]   render once and exit
//!   cc-monitor --ask <text>    ask the list-page assistant once and exit
//!   cc-monitor hook|statusline what Claude Code runs (stdin: event JSON), see setup.rs
//!   --device <ip> / --port <n> / --claude <path>   override config.toml (see config.rs)
//!   --theme bitmap|system      font style (default bitmap)
//!   --no-usage-poll            don't run the hidden `claude -p` usage query
//!   --tray / --console         force tray or console mode
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod assistant;
mod bdf;
mod config;
mod device;
mod finder;
mod hookcmd;
mod log;
mod messaging;
mod registry;
mod render;
mod setup;
mod simwin;
mod state;
mod transcript;
mod tray;
mod usage;
mod voice;

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State as AxState},
    http::header,
    response::{Html, IntoResponse},
    routing::{get, post},
};
use chrono::Local;
use render::Fonts;
use state::{Change, State, Voice, VoiceStage};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, oneshot};

/// Minimum spacing between ordinary pushes; attention changes go out immediately.
const MIN_INTERVAL: Duration = Duration::from_secs(10);
/// After this long without a key press the screen returns to the overview.
const KEY_IDLE: Duration = Duration::from_secs(60);
/// How long a permission request waits for the device before VS Code handles it as usual.
const PERM_WAIT: Duration = Duration::from_secs(30);
/// …kept open while keys are being pressed (several questions, slow frames), up to this.
pub const PERM_MAX: Duration = Duration::from_secs(600);
/// Recognised text not confirmed within this time is dropped (never sent by default).
const VOICE_CONFIRM: Duration = Duration::from_secs(60);
/// How long the "sent" / error note stays up.
/// How often to look for VS Code windows opening or closing a session.
const REGISTRY_SCAN: Duration = Duration::from_secs(3);
const VOICE_RESULT: Duration = Duration::from_secs(4);

pub struct App {
    pub state: Mutex<State>,
    pub dirty: Mutex<Change>,
    pub frame: Mutex<(u64, Vec<u8>)>,
    pub wake: Notify,
    pub last_key: Mutex<Option<Instant>>,
    /// Answer channels of waiting PermissionRequest hooks, by `PermPrompt::id`.
    /// The value sent is the hook's `decision` object, or None to hand back to VS Code.
    perm_tx: Mutex<HashMap<u64, oneshot::Sender<Option<serde_json::Value>>>>,
    next_perm: AtomicU64,
    /// Someone can answer on a screen: the device is connected, or the simulator page polled recently.
    pub device_online: AtomicBool,
    /// Where the device link should connect (empty: no device). Changed from the settings strip.
    pub device_target: Mutex<String>,
    /// What the device link is doing, for the settings strip.
    pub device_status: Mutex<String>,
    /// The device's own id (empty until first connected). See config.rs.
    pub device_id: Mutex<String>,
    last_view: Mutex<Option<Instant>>,
    /// claude executable, for the list-page assistant.
    claude: String,
}

impl App {
    fn new(state: State, claude: String) -> Self {
        Self {
            state: Mutex::new(state),
            dirty: Mutex::new(Change::Urgent),
            frame: Mutex::new((0, Vec::new())),
            wake: Notify::new(),
            last_key: Mutex::new(None),
            perm_tx: Mutex::new(HashMap::new()),
            next_perm: AtomicU64::new(1),
            device_online: AtomicBool::new(false),
            device_target: Mutex::new(String::new()),
            device_status: Mutex::new(String::new()),
            device_id: Mutex::new(String::new()),
            last_view: Mutex::new(None),
            claude,
        }
    }

    pub fn mark(&self, c: Change) {
        if c != Change::None {
            let mut d = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
            *d = d.max(c);
            self.wake.notify_one();
        }
    }

    pub fn set_device_status(&self, s: impl Into<String>) {
        *self.device_status.lock().unwrap_or_else(|e| e.into_inner()) = s.into();
    }

    fn watched(&self) -> bool {
        self.device_online.load(Ordering::SeqCst)
            || self.last_view.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < Duration::from_secs(5))
    }

    /// Keys go to whatever is on top: the voice screen, then a permission request, then the list.
    pub fn key(self: &Arc<Self>, k: &str) {
        *self.last_key.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = st.voice.clone() {
            match (&v.stage, k) {
                (VoiceStage::Confirm(text), "ok") => match v.target.clone() {
                    Some(target) => {
                        st.voice.as_mut().unwrap().stage = VoiceStage::Sending;
                        self.clone().send_voice(target, text.clone());
                    }
                    None => st.voice = None,
                },
                (VoiceStage::Confirm(_), "down") => {
                    let next = st.next_target(v.target.as_deref());
                    st.voice.as_mut().unwrap().target = next;
                }
                (VoiceStage::Sending, _) => {}
                (VoiceStage::Done { .. } | VoiceStage::Reply(_), _) | (_, "up") => st.voice = None,
                _ => {}
            }
        } else if let Some(p) = st.perms.first_mut() {
            let id = p.id;
            let decision = if p.questions.is_empty() {
                // Ordinary tool: up/down pick a way to answer (allow, allow and remember,
                // deny, decide on the computer), OK confirms.
                let n = p.choices.len().max(1);
                match k {
                    "up" => { p.cursor = (p.cursor + n - 1) % n; None }
                    "down" => { p.cursor = (p.cursor + 1) % n; None }
                    "ok" => Some(p.choices.get(p.cursor).and_then(|c| c.decision.clone())),
                    _ => None,
                }
            } else {
                // Question: up/down pick an option (the last row is "answer on the computer"), OK confirms.
                let n = p.questions[p.step].options.len() + 1;
                match k {
                    "up" => { p.cursor = (p.cursor + n - 1) % n; None }
                    "down" => { p.cursor = (p.cursor + 1) % n; None }
                    "ok" if p.cursor == n - 1 => Some(None),
                    "ok" => {
                        p.answers.push(p.questions[p.step].options[p.cursor].clone());
                        p.step += 1;
                        p.cursor = 0;
                        (p.step == p.questions.len()).then(|| {
                            let answers: serde_json::Map<String, serde_json::Value> =
                                p.questions.iter().zip(&p.answers).map(|(q, a)| (q.text.clone(), a.clone().into())).collect();
                            let mut input = p.input.clone();
                            input["answers"] = answers.into();
                            Some(serde_json::json!({"behavior": "allow", "updatedInput": input}))
                        })
                    }
                    _ => None,
                }
            };
            if let Some(d) = decision {
                st.perms.retain(|p| p.id != id);
                if let Some(tx) = self.perm_tx.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                    let _ = tx.send(d);
                }
            }
        } else {
            st.key(k);
        }
        drop(st);
        self.mark(Change::Urgent);
    }

    /// Device (or simulator) started recording.
    pub fn voice_listen(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let target = st.voice_target();
        st.voice = Some(Voice { stage: VoiceStage::Listening, target, since: Local::now() });
        drop(st);
        self.mark(Change::Urgent);
    }

    /// A recording that did not arrive whole: nothing to transcribe.
    pub fn voice_failed(&self, msg: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let target = st.voice.as_ref().and_then(|v| v.target.clone()).or_else(|| st.voice_target());
        st.voice = Some(Voice { stage: VoiceStage::Done { ok: false, msg: msg.into() }, target, since: Local::now() });
        drop(st);
        self.mark(Change::Urgent);
    }

    /// A finished recording: transcribe it, then ask for confirmation.
    pub fn voice_audio(self: &Arc<Self>, samples: Vec<i16>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let target = st.voice.as_ref().and_then(|v| v.target.clone()).or_else(|| st.voice_target());
            st.voice = Some(Voice { stage: VoiceStage::Transcribing, target, since: Local::now() });
        }
        self.mark(Change::Urgent);
        let app = self.clone();
        tokio::spawn(async move {
            let r = voice::transcribe(samples).await;
            let mut st = app.state.lock().unwrap_or_else(|e| e.into_inner());
            // Cancelled (up) while transcribing: drop the result.
            let Some(v) = st.voice.as_mut().filter(|v| v.stage == VoiceStage::Transcribing) else { return };
            v.since = Local::now();
            v.stage = match (r, v.target.is_some()) {
                (Ok(text), true) => VoiceStage::Confirm(text),
                (Ok(_), false) => VoiceStage::Done { ok: false, msg: "没有可以发送的会话".into() },
                (Err(e), _) => VoiceStage::Done { ok: false, msg: e },
            };
            drop(st);
            app.mark(Change::Urgent);
        });
    }

    fn send_voice(self: Arc<Self>, target: String, text: String) {
        tokio::spawn(async move {
            let stage = if target == assistant::ID {
                match assistant::ask(&self.claude, &text).await {
                    Ok(reply) => VoiceStage::Reply(reply),
                    Err(e) => VoiceStage::Done { ok: false, msg: e },
                }
            } else {
                let msg = format!("（用户在桌面设备上用语音说的话）{text}");
                match messaging::send(&target, &msg).await {
                    Ok(()) => VoiceStage::Done { ok: true, msg: String::new() },
                    Err(e) => VoiceStage::Done { ok: false, msg: e },
                }
            };
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // Still the same voice screen (not cancelled meanwhile)?
            if let Some(v) = st.voice.as_mut().filter(|v| v.stage == VoiceStage::Sending) {
                v.since = Local::now();
                v.stage = stage;
            }
            drop(st);
            self.mark(Change::Urgent);
        });
    }

    /// Drop a session's pending permission prompts (it moved on, e.g. answered in VS Code).
    fn drop_perms(&self, session: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut tx = self.perm_tx.lock().unwrap_or_else(|e| e.into_inner());
        st.perms.retain(|p| {
            let keep = p.session != session;
            if !keep {
                tx.remove(&p.id);
            }
            keep
        });
    }
}

fn arg(name: &str) -> Option<String> {
    let a: Vec<String> = std::env::args().collect();
    a.iter().position(|x| x == name).and_then(|i| a.get(i + 1).cloned())
}
fn flag(name: &str) -> bool {
    std::env::args().any(|x| x == name)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Claude Code hooks: stdin/stdout are pipes, keep them as they are.
    if let Some(mode) = std::env::args().nth(1).filter(|m| m == "hook" || m == "statusline") {
        hookcmd::run(&mode, config::get().port);
        return Ok(());
    }
    // Release builds are GUI programs (no console window when double-clicked); borrow the
    // terminal's console when started from one, so --render / --ask still print.
    #[cfg(not(debug_assertions))]
    unsafe {
        windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
    log::install_panic_hook();
    let one_shot = arg("--render").is_some() || arg("--ask").is_some();
    let tray = flag("--tray") || (cfg!(not(debug_assertions)) && !one_shot && !flag("--console"));
    let runtime = || tokio::runtime::Builder::new_multi_thread().enable_all().build();
    if tray {
        if hookcmd::show_running(config::get().port) {
            return Ok(()); // already running: it shows its window instead
        }
        return tray::run(config::get().port, move || {
            runtime().map_err(|e| e.to_string())?.block_on(serve()).map_err(|e| e.to_string())
        });
    }
    runtime()?.block_on(serve())
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let theme = match arg("--theme") {
        Some(t) => render::Theme::parse(&t).ok_or("--theme 只能是 bitmap / system")?,
        None => render::Theme::Bitmap,
    };
    let fonts = Arc::new(Fonts::load_system(theme)?);
    let cfg = config::get();
    log::line(&format!("start {} {:?}", env!("CARGO_PKG_VERSION"), std::env::current_exe().unwrap_or_default()));
    let claude = cfg.claude.clone();
    let app = Arc::new(App::new(State::default(), claude.clone()));
    if flag("--demo") {
        demo(&mut app.state.lock().unwrap_or_else(|e| e.into_inner()));
    } else {
        // Restore sessions that were already running before the monitor started.
        app.state.lock().unwrap_or_else(|e| e.into_inner()).reconcile(&registry::scan(), Local::now());
        app.state.lock().unwrap_or_else(|e| e.into_inner()).account = state::Account::load();
    }

    if let Some(text) = arg("--ask") {
        // Try the list-page assistant from the command line.
        match assistant::ask(&claude, &text).await {
            Ok(reply) => println!("{reply}"),
            Err(e) => eprintln!("助手出错: {e}"),
        }
        return Ok(());
    }
    if let Some(out) = arg("--render") {
        let mut st = app.state.lock().unwrap_or_else(|e| e.into_inner());
        // Render after every key, as the live loop would (paging needs the page count).
        for k in arg("--keys").unwrap_or_default().split(',').filter(|k| !k.trim().is_empty()) {
            render::render(&st, &fonts, Local::now(), config::rotation()).1.apply(&mut st);
            st.key(k.trim());
        }
        let png = render::render(&st, &fonts, Local::now(), config::rotation()).0.to_png();
        drop(st);
        std::fs::write(&out, png)?;
        println!("wrote {out}");
        return Ok(());
    }

    let port = cfg.port;
    *app.device_target.lock().unwrap_or_else(|e| e.into_inner()) = cfg.device.trim().to_string();
    *app.device_id.lock().unwrap_or_else(|e| e.into_inner()) = cfg.device_id.trim().to_ascii_lowercase();
    // (target, link): reopened when the settings strip changes the target.
    let mut device: Option<(String, device::DeviceLink)> = None;
    // Speech recognition is fetched on first start (about 560 MB), in the background.
    voice::setup::ensure();
    // Plan usage via a hidden headless `claude -p` (see usage.rs). Dies with this process.
    let poller = (!flag("--no-usage-poll"))
        .then(|| usage::spawn(app.clone(), claude.clone()));

    // Changes on every start; the simulator page reloads itself when it sees a new value.
    let boot = Local::now().timestamp_millis().to_string();
    let router = Router::new()
        .route("/", get(|| async { Html(include_str!("sim.html")) }))
        .route("/screen.png", get(screen))
        .route("/version", get(version))
        .route("/boot", get(move || std::future::ready(boot.clone())))
        .route("/hook", post(hook))
        .route("/statusline", post(statusline))
        .route("/key/{k}", post(key))
        .route("/permission", post(permission))
        .route("/settings", get(settings_get).post(settings_set))
        .route("/scan", post(scan))
        .route("/show", post(move || async move {
            // Another start of the exe: show the simulator window (the browser without a tray).
            if !tray::request_open() {
                tray::open_url(&format!("http://127.0.0.1:{port}/"));
            }
            hookcmd::SHOW_REPLY
        }))
        .route("/voice/start", post(voice_start))
        // Raw PCM: 16 kHz x 2 bytes = 32 KB/s, so allow a few minutes.
        .route("/voice", post(voice_audio).layer(axum::extract::DefaultBodyLimit::max(16 << 20)))
        .with_state(app.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("端口 {port} 用不了（可能已经有一个 cc-monitor 在运行）：{e}"))?;
    println!("cc-monitor: http://127.0.0.1:{port}/  (hooks → /hook, statusLine → /statusline)");
    tokio::spawn(async move { axum::serve(listener, router).await });

    // Render / push loop. The stored permit makes the first frame render immediately.
    app.wake.notify_one();
    let mut last_push: Option<Instant> = None;
    let mut last_minute = String::new();
    let mut last_scan = Instant::now();
    let mut live_ids: Vec<String> = Vec::new();
    let mut last_png: Vec<u8> = Vec::new();
    let mut last_rot = config::rotation();
    // Open conversation view: (transcript, its length when last looked at).
    let mut watched_conv: Option<(String, u64)> = None;
    loop {
        tokio::select! {
            _ = app.wake.notified() => {},
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            _ = tokio::signal::ctrl_c() => break,
        }
        let now = Local::now();
        // Return to the overview a while after the last key press.
        let idle_keys = app.last_key.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() >= KEY_IDLE);
        if idle_keys {
            *app.last_key.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if app.state.lock().unwrap_or_else(|e| e.into_inner()).clear_selection() {
                app.mark(Change::Urgent);
            }
        }
        // Voice screen timeouts.
        {
            let mut st = app.state.lock().unwrap_or_else(|e| e.into_inner());
            let age = st.voice.as_ref().map(|v| (now - v.since).to_std().unwrap_or_default());
            let expired = match (st.voice.as_ref().map(|v| &v.stage), age) {
                (Some(VoiceStage::Confirm(_)), Some(a)) => a >= VOICE_CONFIRM,
                (Some(VoiceStage::Done { .. }), Some(a)) => a >= VOICE_RESULT,
                (Some(VoiceStage::Listening), Some(a)) => a >= Duration::from_secs(180),
                _ => false,
            };
            if expired {
                st.voice = None;
                drop(st);
                app.mark(Change::Urgent);
            }
        }
        // Elapsed-minute labels and the footer clock change once a minute.
        // Sessions opened or closed show up within a few seconds: the registry is a handful of
        // small files, so look at it often, but only do the full reconcile when the set changed.
        let mut opened_or_closed = false;
        if !flag("--demo") && last_scan.elapsed() >= REGISTRY_SCAN {
            last_scan = Instant::now();
            let mut ids: Vec<String> = registry::scan().into_iter().map(|e| e.session_id).collect();
            ids.sort();
            opened_or_closed = ids != live_ids;
            live_ids = ids;
        }
        let minute = now.format("%H:%M").to_string();
        if minute != last_minute || opened_or_closed {
            last_minute = minute;
            let live = if flag("--demo") { None } else { Some(registry::scan()) };
            let mut st = app.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(live) = &live {
                st.reconcile(live, now);
            }
            st.prune(now);
            drop(st);
            app.mark(Change::Normal);
        }
        // Open conversation view: what Claude says shows up in its transcript, often with no
        // hook event that changes anything else (same tool again, text between tool calls).
        // A stat a second is cheap; the push itself is still held to MIN_INTERVAL.
        let conv = {
            let st = app.state.lock().unwrap_or_else(|e| e.into_inner());
            st.selected.as_ref().filter(|_| st.detail).and_then(|id| st.sessions.get(id)).and_then(|s| s.transcript.clone())
        };
        match conv {
            Some(path) => {
                let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let grew = matches!(&watched_conv, Some((p, l)) if *p == path && *l != len);
                watched_conv = Some((path, len));
                if grew {
                    app.mark(Change::Normal);
                }
            }
            None => watched_conv = None,
        }
        // Device address set (or changed) in the settings strip: reconnect, resend the frame.
        let target = app.device_target.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if device.as_ref().map(|(t, _)| t.as_str()) != Some(target.as_str()).filter(|t| !t.is_empty()) {
            if let Some((_, d)) = device.take() {
                d.shutdown().await;
                app.device_online.store(false, Ordering::SeqCst);
            }
            if target.is_empty() {
                app.set_device_status("");
            } else {
                app.set_device_status("正在连接…");
                device = Some((target.clone(), device::spawn(target, app.clone())));
                last_png.clear();
                app.mark(Change::Urgent);
            }
        }
        // Turned in the tray menu: redraw now.
        let rot = config::rotation();
        if rot != last_rot {
            last_rot = rot;
            last_png.clear();
            app.mark(Change::Urgent);
        }
        let change = *app.dirty.lock().unwrap_or_else(|e| e.into_inner());
        let due = match change {
            Change::None => false,
            Change::Urgent => true,
            Change::Normal => last_push.is_none_or(|t| t.elapsed() >= MIN_INTERVAL),
        };
        if !due {
            continue;
        }
        *app.dirty.lock().unwrap_or_else(|e| e.into_inner()) = Change::None;
        // The simulator shows the screen upright; the device gets it turned onto its panel.
        let canvas = {
            let mut st = app.state.lock().unwrap_or_else(|e| e.into_inner());
            let (canvas, drawn) = render::render(&st, &fonts, now, rot);
            drawn.apply(&mut st);
            canvas
        };
        let png = canvas.to_png();
        if png == last_png {
            continue;
        }
        last_png = png.clone();
        last_push = Some(Instant::now());
        {
            let mut f = app.frame.lock().unwrap_or_else(|e| e.into_inner());
            f.0 += 1;
            f.1 = png;
        }
        if let Some((_, d)) = &device {
            d.push(canvas.to_panel(rot).to_png());
        }
    }
    if let Some(p) = poller {
        p.abort();
    }
    if let Some((_, d)) = device {
        d.shutdown().await;
    }
    Ok(())
}

async fn screen(AxState(app): AxState<Arc<App>>) -> impl IntoResponse {
    *app.last_view.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    let png = app.frame.lock().unwrap_or_else(|e| e.into_inner()).1.clone();
    ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")], png)
}
async fn version(AxState(app): AxState<Arc<App>>) -> String {
    *app.last_view.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    app.frame.lock().unwrap_or_else(|e| e.into_inner()).0.to_string()
}
/// One log line per hook event: name, session id prefix, project folder.
fn log_hook(event: &str, v: &serde_json::Value) {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    let id: String = s("session_id").chars().take(8).collect();
    let project = s("cwd").rsplit(['/', '\\']).next().unwrap_or("");
    let tool = s("tool_name");
    log::line(&format!("hook {event} {id} {project} {tool}"));
}

/// Events from the monitor's own background Claude (usage poll, assistant), recognised by the
/// folder it runs in. Not by an environment variable: those leak into anything it starts.
fn internal(v: &serde_json::Value) -> bool {
    let cwd = v.get("cwd").and_then(|c| c.as_str()).unwrap_or("");
    usage::is_internal_cwd(cwd) || assistant::is_internal_cwd(cwd)
}

async fn hook(AxState(app): AxState<Arc<App>>, body: Bytes) -> &'static str {
    if let Some(v) = serde_json::from_slice::<serde_json::Value>(&body).ok().filter(|v| !internal(v)) {
        let event = v.get("hook_event_name").and_then(|e| e.as_str()).unwrap_or("");
        log_hook(event, &v);
        let c = app.state.lock().unwrap_or_else(|e| e.into_inner()).apply_hook(&v, Local::now());
        if matches!(event, "UserPromptSubmit" | "Stop" | "StopFailure" | "SessionEnd") {
            if let Some(id) = v.get("session_id").and_then(|s| s.as_str()) {
                app.drop_perms(id);
            }
        }
        app.mark(c);
    }
    ""
}

/// PermissionRequest hook (synchronous): hold it up to PERM_WAIT for an answer from the
/// device. An empty reply leaves the decision to VS Code's own prompt.
async fn permission(AxState(app): AxState<Arc<App>>, body: Bytes) -> String {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) else { return String::new() };
    if internal(&v) {
        return String::new();
    }
    let now = Local::now();
    log_hook("PermissionRequest", &v);
    if let Some(sg) = v.get("permission_suggestions").and_then(|s| s.as_array()).filter(|a| !a.is_empty()) {
        let kinds: Vec<String> = sg
            .iter()
            .map(|s| format!("{}/{}", s["type"].as_str().unwrap_or("?"), s["destination"].as_str().unwrap_or("?")))
            .collect();
        log::line(&format!("  suggestions {}", kinds.join(" ")));
    }
    let c = app.state.lock().unwrap_or_else(|e| e.into_inner()).apply_hook(&v, now);
    app.mark(c);
    if !app.watched() {
        return String::new(); // nobody at the device: don't delay VS Code
    }
    let id = app.next_perm.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel();
    app.perm_tx.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
    app.state.lock().unwrap_or_else(|e| e.into_inner()).perms.push(state::PermPrompt::new(id, &v, now));
    app.mark(Change::Urgent);
    // Wait PERM_WAIT from the request or the last key press, whichever is later: answering
    // three questions on the device takes longer than 30 s, and the prompt must not vanish
    // while someone is at it (2026-12-11: it did, after the second question).
    let start = tokio::time::Instant::now();
    let mut rx = rx;
    let answer = loop {
        let last = app.last_key.lock().unwrap_or_else(|e| e.into_inner()).map(tokio::time::Instant::from_std);
        let deadline = (last.filter(|t| *t > start).unwrap_or(start) + PERM_WAIT).min(start + PERM_MAX);
        tokio::select! {
            r = &mut rx => break Ok(r),
            _ = tokio::time::sleep_until(deadline) => {
                let again = app.last_key.lock().unwrap_or_else(|e| e.into_inner()).map(tokio::time::Instant::from_std);
                if again == last || tokio::time::Instant::now() >= start + PERM_MAX {
                    break Err(());
                }
            }
        }
    };
    app.state.lock().unwrap_or_else(|e| e.into_inner()).perms.retain(|p| p.id != id);
    app.perm_tx.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    app.mark(Change::Urgent);
    let Ok(Ok(Some(decision))) = answer else { return String::new() };
    serde_json::json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": decision}}).to_string()
}

/// Simulator: recording started (the device reports this through the SDK instead).
async fn voice_start(AxState(app): AxState<Arc<App>>) -> &'static str {
    app.voice_listen();
    ""
}

/// Simulator: finished recording as raw 16 kHz mono PCM16 little-endian.
async fn voice_audio(AxState(app): AxState<Arc<App>>, body: Bytes) -> &'static str {
    let samples = body.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    app.voice_audio(samples);
    ""
}
async fn statusline(AxState(app): AxState<Arc<App>>, body: Bytes) -> String {
    let mut st = app.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(v) = serde_json::from_slice(&body) {
        let c = st.apply_statusline(&v, Local::now());
        drop(st);
        app.mark(c);
        st = app.state.lock().unwrap_or_else(|e| e.into_inner());
    }
    st.statusline_text()
}
/// Settings strip in the simulator page: device address and its link, screen orientation.
async fn settings_get(AxState(app): AxState<Arc<App>>) -> impl IntoResponse {
    let v = serde_json::json!({
        "device": *app.device_target.lock().unwrap_or_else(|e| e.into_inner()),
        "status": *app.device_status.lock().unwrap_or_else(|e| e.into_inner()),
        "online": app.device_online.load(Ordering::SeqCst),
        "id": *app.device_id.lock().unwrap_or_else(|e| e.into_inner()),
        "rotation": config::rotation(),
        "rotations": config::ROTATIONS.iter().map(|(r, l)| serde_json::json!([r, l])).collect::<Vec<_>>(),
    });
    ([(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], v.to_string())
}

/// A JSON request from our own simulator page (see settings_set).
fn from_own_page(headers: &header::HeaderMap) -> bool {
    let port = config::get().port;
    let own = [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}")];
    let origin_ok = headers.get(header::ORIGIN).is_none_or(|o| own.iter().any(|s| o.as_bytes() == s.as_bytes()));
    let json = headers.get(header::CONTENT_TYPE).is_some_and(|c| c.as_bytes().starts_with(b"application/json"));
    origin_ok && json
}

/// Note 4s on the network, for the device list in the settings strip: this PC's /24, the
/// current device address's, and the one typed in the address field (`{"near": "192.168.0."}`,
/// any IP or its first three numbers). About 6 s; one search at a time.
async fn scan(AxState(app): AxState<Arc<App>>, headers: header::HeaderMap, body: Bytes) -> (axum::http::StatusCode, String) {
    if !from_own_page(&headers) {
        return (axum::http::StatusCode::FORBIDDEN, "只接受本机模拟器页面的请求".into());
    }
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let typed = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("near").and_then(|n| n.as_str()).and_then(finder::network_of));
    let target = app.device_target.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let id = app.device_id.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let found = finder::scan(&[finder::network_of(&target), typed].into_iter().flatten().collect::<Vec<_>>()).await;
    log::line(&format!("settings: 搜索设备，找到 {} 台", found.len()));
    let list: Vec<_> = found
        .iter()
        .map(|(ip, d)| serde_json::json!({"ip": ip.to_string(), "id": d, "current": !id.is_empty() && *d == id}))
        .collect();
    (axum::http::StatusCode::OK, serde_json::json!({ "devices": list }).to_string())
}

/// Change settings: `{"device": "192.168.0.126"}` (with `"id"` when picked from the device
/// list) and/or `{"rotation": 90}`. Applied now and
/// kept in config.toml. Only from our own page: a JSON body can't be posted cross-site without
/// a CORS preflight (which this server doesn't answer), and a foreign Origin is refused, so
/// another web page can't point the device link somewhere else.
async fn settings_set(AxState(app): AxState<Arc<App>>, headers: header::HeaderMap, body: Bytes) -> (axum::http::StatusCode, String) {
    use axum::http::StatusCode;
    if !from_own_page(&headers) {
        return (StatusCode::FORBIDDEN, "只接受本机模拟器页面的设置".into());
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "格式不对".into());
    };
    if let Some(d) = v.get("device").and_then(|d| d.as_str()) {
        let d = d.trim();
        if !config::valid_device(d) {
            return (StatusCode::BAD_REQUEST, "IP 格式不对，例如 192.168.0.126".into());
        }
        if let Err(e) = config::set_device(d) {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("没能写进设置文件：{e}"));
        }
        // A new address may be another device: forget the old id and learn it on connect.
        // Typing an id binds to that device straight away.
        // Picked from the device list, the id comes along: bound at once.
        let picked = v.get("id").and_then(|i| i.as_str()).filter(|i| config::is_device_id(i));
        let id = if config::is_device_id(d) { d } else { picked.unwrap_or("") }.to_ascii_lowercase();
        let changed = *app.device_target.lock().unwrap_or_else(|e| e.into_inner()) != d;
        if changed || !id.is_empty() {
            if let Err(e) = config::set_device_id(&id) {
                return (StatusCode::INTERNAL_SERVER_ERROR, format!("没能写进设置文件：{e}"));
            }
            *app.device_id.lock().unwrap_or_else(|e| e.into_inner()) = id;
        }
        log::line(&format!("settings: device = {d:?}"));
        *app.device_target.lock().unwrap_or_else(|e| e.into_inner()) = d.to_string();
        app.wake.notify_one();
    }
    if let Some(r) = v.get("rotation").and_then(|r| r.as_u64()) {
        if let Err(e) = config::set_rotation(r as u16) {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("没能写进设置文件：{e}"));
        }
        app.wake.notify_one();
    }
    (StatusCode::OK, "ok".into())
}

async fn key(AxState(app): AxState<Arc<App>>, Path(k): Path<String>) -> &'static str {
    app.key(&k);
    ""
}

fn demo(st: &mut State) {
    use serde_json::json;
    let now = Local::now();
    let ago = |m: i64| now - chrono::Duration::minutes(m);
    // `CC_MONITOR_PLAN=Ultra`: another plan name.
    let plan = std::env::var("CC_MONITOR_PLAN").unwrap_or_else(|_| "Max 5x".into());
    st.account = Some(state::Account { plan, email: "someone@example.com".into() });
    st.device = Some(state::DeviceInfo { battery: Some(87), charging: Some(true), rssi: Some(-64) });
    let ev = |st: &mut State, id: &str, cwd: &str, e: &str, tool: &str, t| {
        st.apply_hook(&json!({"hook_event_name": e, "session_id": id, "cwd": cwd, "tool_name": tool}), t);
    };
    ev(st, "1", r"C:\src\invoice-parser", "UserPromptSubmit", "", ago(23));
    ev(st, "1", r"C:\src\invoice-parser", "PreToolUse", "Bash", ago(23));
    ev(st, "2", r"C:\src\cc-monitor", "UserPromptSubmit", "", ago(4));
    ev(st, "2", r"C:\src\cc-monitor", "PermissionRequest", "Edit", ago(1));
    ev(st, "3", r"C:\src\weather-app", "Stop", "", ago(7));
    ev(st, "4", r"C:\src\home-lab", "UserPromptSubmit", "", ago(75));
    ev(st, "4", r"C:\src\home-lab", "PreToolUse", "Grep", ago(75));
    ev(st, "5", r"C:\src\cc-monitor", "Notification", "", ago(2));
    st.apply_hook(&json!({"hook_event_name": "Notification", "session_id": "5", "cwd": r"C:\src\cc-monitor",
                          "notification_type": "idle_prompt", "message": "Claude is waiting for your input"}), ago(2));
    ev(st, "6", r"C:\src\dotfiles", "SessionStart", "", ago(30));
    let reset5 = (now + chrono::Duration::minutes(134)).timestamp();
    let reset7 = (now + chrono::Duration::days(3)).timestamp();
    // `CC_MONITOR_DEMO=no5h`: a plan without a 5-hour window.
    let five = (std::env::var("CC_MONITOR_DEMO").as_deref() != Ok("no5h"))
        .then(|| json!({"used_percentage": 37.4, "resets_at": reset5}));
    st.apply_statusline(&json!({"rate_limits": {
        "five_hour": five,
        "seven_day": {"used_percentage": 62.0, "resets_at": reset7}}}), now);
    // `CC_MONITOR_DEMO=reply` / `asking`: the assistant's screens.
    let stage = match std::env::var("CC_MONITOR_DEMO").as_deref() {
        Ok("reply") => Some(VoiceStage::Reply(
            "weather-app 在 C:\\src\\weather-app。\n\n顶层文件夹有 android、docs、src。另外有 package.json 和 README.md 两个文件。".into(),
        )),
        Ok("asking") => Some(VoiceStage::Sending),
        _ => None,
    };
    st.voice = stage.map(|stage| Voice { stage, target: Some(assistant::ID.into()), since: now });
}
