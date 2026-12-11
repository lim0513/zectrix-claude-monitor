//! Push frames to a Note 4 through zectrix-sdk; map its keys to App::key and its
//! recordings (hold Confirm) to push-to-talk.
//! Not yet tested on hardware.
use crate::App;
use crate::state::{Change, DeviceInfo};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use zectrix_sdk::{Device, Event, ImageFormat, Key, KeyAction, OpenOptions, RecordingEnd};

pub struct DeviceLink {
    frames: watch::Sender<Option<Vec<u8>>>,
    task: tokio::task::JoinHandle<()>,
    stop: watch::Sender<bool>,
}

impl DeviceLink {
    /// Only the newest frame matters; older unsent frames are replaced.
    pub fn push(&self, png: Vec<u8>) {
        let _ = self.frames.send(Some(png));
    }
    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(4), self.task).await;
    }
}

pub fn spawn(target: String, app: Arc<App>) -> DeviceLink {
    let (frames, rx) = watch::channel(None);
    let (stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(run(target, app, rx, stop_rx));
    DeviceLink { frames, task, stop }
}

async fn run(target: String, app: Arc<App>, mut frames: watch::Receiver<Option<Vec<u8>>>, mut stop: watch::Receiver<bool>) {
    let mut backoff = Duration::from_secs(2);
    // Searching takes several seconds and ~500 packets: not on every retry.
    let mut searched: Option<std::time::Instant> = None;
    let mut may_search = move || {
        let due = searched.is_none_or(|t| t.elapsed() >= SEARCH_EVERY);
        if due {
            searched = Some(std::time::Instant::now());
        }
        due
    };
    while !*stop.borrow() {
        let opened = Device::open(OpenOptions {
            target: Some(target.clone()),
            client_name: Some("Claude Monitor".into()),
        })
        .await;
        let want = app.device_id.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let device = match opened {
            Ok(d) => {
                let got = d.summary.id.to_ascii_lowercase();
                if want.is_empty() && crate::config::is_device_id(&got) {
                    remember_id(&app, &got);
                } else if !want.is_empty() && got != want {
                    // DHCP gave this address to another Note 4: leave it alone, look for ours.
                    crate::log::line(&format!("device: {target} 上现在是另一台设备 {got}，不是 {want}"));
                    let _ = d.close().await;
                    if may_search() && relocate(&target, &want, &app).await {
                        return;
                    }
                    app.set_device_status(format!("{target} 上是另一台设备，没找到 {want}（{}s 后重试）", backoff.as_secs()));
                    tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = stop.changed() => break }
                    backoff = (backoff * 2).min(Duration::from_secs(10));
                    continue;
                }
                Arc::new(d)
            }
            Err(e) => {
                // Gone from its address (DHCP): look for it by id around the old one.
                if !want.is_empty() && !crate::config::is_device_id(&target) && may_search() {
                    app.set_device_status("连不上，正在按设备 ID 找…");
                    if relocate(&target, &want, &app).await {
                        return;
                    }
                }
                crate::log::line(&format!("device: 连接失败 {e}，{}s 后重试", backoff.as_secs()));
                app.set_device_status(format!("连不上：{e}（{}s 后重试）", backoff.as_secs()));
                tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = stop.changed() => break }
                backoff = (backoff * 2).min(Duration::from_secs(10));
                continue;
            }
        };
        crate::log::line(&format!("device: 已连接 {target}"));
        app.set_device_status(format!("已连接（{}）", chrono::Local::now().format("%H:%M")));
        app.device_online.store(true, std::sync::atomic::Ordering::SeqCst);
        backoff = Duration::from_secs(2);
        // Battery and Wi-Fi first, so the frame resent below already shows them.
        read_status(&device, &app).await;
        frames.mark_changed(); // resend the current frame after (re)connecting

        // While the device records, the link is left to its audio: no frames, no status reads.
        // Recording frames are not resent, and a picture pushed alongside them on a slow link
        // is what loses a run of them. The device shows its own "listening" popup meanwhile.
        let (rec_tx, mut recording) = tokio::sync::watch::channel(false);
        let events = {
            let (d, app) = (device.clone(), app.clone());
            tokio::spawn(async move {
                while let Ok(Some(ev)) = d.next_event().await {
                    match ev {
                        // As the device stands: upside down, up and down swap places.
                        Event::Key { key, action: KeyAction::Short } => app.key(crate::config::device_key(match key {
                            Key::Up => "up",
                            Key::Down => "down",
                            Key::Confirm => "ok",
                        })),
                        // Holding Confirm records on the device (push-to-talk).
                        // The device shows its own "listening" popup; no page of ours over it.
                        Event::RecordingStarted => {
                            rec_tx.send_replace(true);
                        }
                        // Frames lost on the way (UDP, no resend) cut the clip short; Whisper
                        // turns such a clip into made-up sentences, so say so instead.
                        Event::RecordingFinished { audio, reason } => match (audio, reason) {
                            (Some(clip), RecordingEnd::Completed | RecordingEnd::Stopped | RecordingEnd::Limit) => {
                                app.voice_audio(clip.samples);
                                rec_tx.send_replace(false);
                            }
                            (clip, _) => {
                                let secs = clip.map_or(0.0, |c| c.samples.len() as f64 / 16_000.0);
                                crate::log::line(&format!("device: 录音不完整 {reason:?}（收到 {secs:.1} 秒）"));
                                app.voice_failed("录音没收全，网络丢包了，请再说一次");
                                rec_tx.send_replace(false);
                            }
                        },
                        Event::Disconnected { reason } => {
                            crate::log::line(&format!("device: 断开 {reason:?}"));
                            break;
                        }
                        _ => {}
                    }
                }
            })
        };

        // Battery, charging, Wi-Fi: once a minute from here (the SDK asks for 30 s or more).
        let mut poll = tokio::time::interval_at(tokio::time::Instant::now() + STATUS_EVERY, STATUS_EVERY);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                r = frames.changed() => if r.is_err() { break },
                _ = poll.tick() => {
                    if !*recording.borrow() {
                        read_status(&device, &app).await;
                    }
                    continue;
                }
                _ = stop.changed() => break,
                _ = wait_finished(&events) => break,
            }
            if *recording.borrow() {
                // Hold the frame until the recording is over (the SDK ends one that stalls
                // for 3 s), then give the "transcribing" page a moment to be drawn and send
                // that: on a slow link every push counts.
                tokio::select! {
                    _ = async {
                        let _ = tokio::time::timeout(Duration::from_secs(120), recording.wait_for(|r| !r)).await;
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    } => {}
                    _ = stop.changed() => break,
                    _ = wait_finished(&events) => break,
                }
            }
            let png = frames.borrow_and_update().clone();
            if let Some(png) = png {
                let t = std::time::Instant::now();
                match device.show_with_format(&png, ImageFormat::Mono).await {
                    Ok(()) => crate::log::line(&format!("device: 已显示 ({} ms)", t.elapsed().as_millis())),
                    Err(zectrix_sdk::Error::Busy) => frames.mark_changed(),
                    Err(e) => {
                        crate::log::line(&format!("device: 显示失败 {e}"));
                        if matches!(e, zectrix_sdk::Error::Disconnected) {
                            break;
                        }
                    }
                }
            }
        }
        events.abort();
        app.set_device_status("断开了，正在重连…");
        set_info(&app, None);
        app.device_online.store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = device.close().await;
    }
}

/// First connect: note which device this is, so it is found again (and no other is used).
fn remember_id(app: &App, id: &str) {
    crate::log::line(&format!("device: 设备 ID {id}，已记下"));
    if let Err(e) = crate::config::set_device_id(id) {
        crate::log::line(&format!("device: 设备 ID 没能写进设置文件 {e}"));
    }
    *app.device_id.lock().unwrap_or_else(|e| e.into_inner()) = id.to_string();
}

/// Search for the device by id. Found at another address: switch the link there (the main
/// loop reopens it, as when the address is changed in the settings strip) and return true.
async fn relocate(target: &str, id: &str, app: &App) -> bool {
    let old = target.parse::<std::net::SocketAddrV4>().ok();
    let near = old.map(|a| *a.ip()).or_else(|| target.parse().ok());
    let Some(ip) = crate::finder::locate(id, near).await else {
        crate::log::line(&format!("device: 按设备 ID {id} 没找到"));
        return false;
    };
    if Some(ip) == near {
        return false; // still there, just not answering yet (busy, packet loss)
    }
    let new = match old {
        Some(a) => format!("{ip}:{}", a.port()),
        None => ip.to_string(),
    };
    crate::log::line(&format!("device: 按设备 ID {id} 找到了，IP {target} → {new}"));
    if let Err(e) = crate::config::set_device(&new) {
        crate::log::line(&format!("device: 新 IP 没能写进设置文件 {e}"));
    }
    *app.device_target.lock().unwrap_or_else(|e| e.into_inner()) = new.clone();
    app.set_device_status(format!("IP 变了，改连 {new}"));
    app.wake.notify_one();
    true
}

const STATUS_EVERY: Duration = Duration::from_secs(60);
const SEARCH_EVERY: Duration = Duration::from_secs(30);

async fn read_status(device: &Device, app: &App) {
    match device.status().await {
        Ok(s) => set_info(app, Some(DeviceInfo { battery: s.battery_percent, charging: s.charging, rssi: s.wifi_rssi_dbm })),
        Err(zectrix_sdk::Error::Busy) => {}
        Err(e) => crate::log::line(&format!("device: 读取电量/信号失败 {e}")),
    }
}

/// New readings redraw at the usual pace; the status row appearing or going away redraws now.
fn set_info(app: &App, info: Option<DeviceInfo>) {
    let old = {
        let mut st = app.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut st.device, info)
    };
    if old.is_some() != info.is_some() {
        app.mark(Change::Urgent);
    } else if old != info {
        app.mark(Change::Normal);
    }
}

async fn wait_finished(h: &tokio::task::JoinHandle<()>) {
    while !h.is_finished() {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
