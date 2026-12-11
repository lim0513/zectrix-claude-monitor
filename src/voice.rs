//! Speech to text with a local whisper.cpp (`whisper-cli.exe` + a ggml model).
//!
//! Looked for in `whisper\` next to the exe (the release layout: `whisper-cli.exe`, its DLLs and
//! `ggml-large-v3-turbo-q5_0.bin` side by side), else `<crate>/whisper/` with the exe under
//! `bin/Release` (development). Override with `CC_MONITOR_WHISPER=<dir>`.
//! Audio is 16 kHz mono PCM16 (what the Note 4 and the simulator send).
use std::path::PathBuf;
use std::time::Duration;

const RATE: usize = 16_000;
const MODEL: &str = "ggml-large-v3-turbo-q5_0.bin";

fn whisper_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("CC_MONITOR_WHISPER") {
        return PathBuf::from(d);
    }
    let beside = crate::config::exe_dir().join("whisper");
    if beside.exists() || cfg!(not(debug_assertions)) {
        return beside;
    }
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/whisper"))
}

/// whisper-cli.exe directly in `dir`, or under `bin/Release` as a whisper.cpp build leaves it.
fn whisper_cli(dir: &std::path::Path) -> PathBuf {
    let flat = dir.join("whisper-cli.exe");
    if flat.exists() { flat } else { dir.join("bin").join("Release").join("whisper-cli.exe") }
}

/// Transcribes a clip and logs its length, level and timing (never the words).
/// With `CC_MONITOR_KEEP_AUDIO=<dir>` each clip is also saved there as a WAV, with what it was
/// heard as beside it: for looking into bad recognition only, off by default.
pub async fn transcribe(samples: Vec<i16>) -> Result<String, String> {
    let started = std::time::Instant::now();
    let r = recognize(&samples).await;
    let (peak, rms) = levels(&samples);
    crate::log::line(&format!(
        "voice: 录音 {:.1} 秒，峰值 {peak:.0} dBFS，平均 {rms:.0} dBFS，识别 {:.1} 秒{}",
        samples.len() as f64 / RATE as f64,
        started.elapsed().as_secs_f64(),
        r.as_ref().err().map(|e| format!("：{e}")).unwrap_or_default(),
    ));
    if let Some(dir) = std::env::var_os("CC_MONITOR_KEEP_AUDIO").map(PathBuf::from) {
        let stem = dir.join(chrono::Local::now().format("%m%d-%H%M%S").to_string());
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(stem.with_extension("wav"), wav_bytes(&samples));
        let text = match &r { Ok(t) => t.clone(), Err(e) => format!("（{e}）") };
        let _ = std::fs::write(stem.with_extension("txt"), text);
    }
    r
}

/// Peak and RMS level in dBFS.
fn levels(samples: &[i16]) -> (f64, f64) {
    let db = |v: f64| 20.0 * (v.max(1.0) / 32768.0).log10();
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) as f64;
    let sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (db(peak), db((sq / samples.len().max(1) as f64).sqrt()))
}

async fn recognize(samples: &[i16]) -> Result<String, String> {
    if samples.len() < RATE / 2 {
        return Err("录音太短".into());
    }
    if too_quiet(samples) {
        return Err("没有听到声音".into());
    }
    let dir = whisper_dir();
    let cli = whisper_cli(&dir);
    let model = dir.join(MODEL);
    if !cli.exists() || !model.exists() {
        return Err(setup::status());
    }
    // The recording goes in on stdin and the text comes back on stdout (`-f -`, `-otxt -of -`):
    // nothing is written to disk.
    let mut cmd = tokio::process::Command::new(&cli);
    cmd.arg("-m").arg(&model)
        .args(["-l", "zh", "-nt", "-np"])
        .args(["-t", &threads().to_string()])
        // Full 30 s encoder window (no `-ac`): a window sized to a short clip makes the
        // decoder repeat itself ("1234567" came back as "一二二三四五六七一一二二三…"), and on
        // the GPU it saves next to nothing.
        .args(["--prompt", "以下是普通话的句子，使用简体中文。"])
        .args(["-f", "-", "-otxt", "-of", "-"])
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().map_err(|e| format!("Whisper 启动失败：{e}"))?;
    let wav = wav_bytes(samples);
    let mut stdin = child.stdin.take().ok_or("Whisper 启动失败")?;
    let feed = async move {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(&wav).await; // closed when dropped: end of input
    };
    let out = tokio::time::timeout(Duration::from_secs(90), async {
        let (_, out) = tokio::join!(feed, child.wait_with_output());
        out
    })
    .await
    .map_err(|_| "识别超时".to_string())?
    .map_err(|e| format!("Whisper 启动失败：{e}"))?;
    if !out.status.success() {
        return Err("Whisper 识别失败".into());
    }
    let text = tidy(&String::from_utf8_lossy(&out.stdout));
    if text.is_empty() { Err("没听清".into()) } else { Ok(text) }
}

/// First start: fetch the model (Hugging Face) into `whisper\` next to the exe, in the
/// background. The release zip already carries whisper-cli built with Vulkan (GPU, falling
/// back to the CPU); only if that is missing is the official CPU build fetched from GitHub.
/// Uses Windows' own curl.exe and tar.exe.
/// The model is downloaded to `.part` with resume, so an interrupted download continues.
pub mod setup {
    use super::{MODEL, whisper_cli, whisper_dir};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Mutex;

    const BIN_URL: &str = "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-x64.zip";
    const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin";
    /// Hugging Face's LFS oid for the file.
    const MODEL_SHA256: &str = "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2";
    const MODEL_MB: u64 = 547;

    enum State {
        Idle,
        Downloading,
        Checking,
        Failed(String),
    }
    static STATE: Mutex<State> = Mutex::new(State::Idle);

    pub fn ready() -> bool {
        let dir = whisper_dir();
        whisper_cli(&dir).exists() && dir.join(MODEL).exists()
    }

    /// Starts the download if anything is missing (and none is running).
    pub fn ensure() {
        if ready() {
            return;
        }
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*st, State::Downloading) {
            return;
        }
        *st = State::Downloading;
        std::thread::spawn(|| {
            let r = install(&whisper_dir());
            *STATE.lock().unwrap_or_else(|e| e.into_inner()) = match r {
                Ok(()) => State::Idle,
                Err(e) => State::Failed(e),
            };
        });
    }

    /// For the voice screen when speech can't be recognised yet.
    pub fn status() -> String {
        let dir = whisper_dir();
        match &*STATE.lock().unwrap_or_else(|e| e.into_inner()) {
            State::Downloading if !whisper_cli(&dir).exists() => "语音包下载中：识别程序".into(),
            State::Downloading => {
                let mb = std::fs::metadata(dir.join(format!("{MODEL}.part"))).map_or(0, |m| m.len() >> 20);
                format!("语音包下载中：{mb} / {MODEL_MB} MB")
            }
            State::Checking => "语音包校验中…".into(),
            State::Failed(e) => format!("语音包下载失败：{e}（重新打开 cc-monitor 会接着下载）"),
            State::Idle => format!("没有语音包（{}）", dir.display()),
        }
    }

    fn system32(exe: &str) -> PathBuf {
        let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        root.join("System32").join(exe)
    }

    fn run(cmd: &mut Command, what: &str) -> Result<(), String> {
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(cmd, 0x0800_0000); // CREATE_NO_WINDOW
        let out = cmd.output().map_err(|e| format!("{what}启动失败：{e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("{what}失败：{}", err.lines().last().unwrap_or("").trim()))
    }

    fn curl(url: &str, to: &Path, resume: bool) -> Result<(), String> {
        let mut c = Command::new(system32("curl.exe"));
        c.args(["-fsSL", "--retry", "3", "--connect-timeout", "30"]);
        if resume {
            c.args(["-C", "-"]);
        }
        run(c.arg("-o").arg(to).arg(url), "下载")
    }

    fn install(dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        if !whisper_cli(dir).exists() {
            let tmp = std::env::temp_dir().join("cc-monitor-whisper");
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(tmp.join("x")).map_err(|e| e.to_string())?;
            let zip = tmp.join("whisper-bin-x64.zip");
            curl(BIN_URL, &zip, false)?;
            // tar.exe in System32 is bsdtar, which reads zip files.
            run(Command::new(system32("tar.exe")).arg("-xf").arg(&zip).arg("-C").arg(tmp.join("x")), "解压")?;
            let cli = find(&tmp.join("x"), "whisper-cli.exe").ok_or("压缩包里没有 whisper-cli.exe")?;
            let from = cli.parent().unwrap();
            for e in std::fs::read_dir(from).map_err(|e| e.to_string())?.flatten() {
                let name = e.file_name().to_string_lossy().to_lowercase();
                if name == "whisper-cli.exe" || name.ends_with(".dll") {
                    std::fs::copy(e.path(), dir.join(e.file_name())).map_err(|e| e.to_string())?;
                }
            }
            let _ = std::fs::remove_dir_all(&tmp);
        }
        let model = dir.join(MODEL);
        if model.exists() {
            return Ok(());
        }
        let part = dir.join(format!("{MODEL}.part"));
        // Resumes a .part left by an earlier run.
        curl(MODEL_URL, &part, true)?;
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = State::Checking;
        let sum = sha256(&part)?;
        if sum != MODEL_SHA256 {
            // Damaged: the next start downloads it again from scratch.
            let _ = std::fs::remove_file(&part);
            return Err("文件校验不对，已删除".into());
        }
        std::fs::rename(&part, &model).map_err(|e| e.to_string())?;
        crate::log::line("voice: 语音模型已下载并校验");
        Ok(())
    }

    /// Lower-case hex SHA-256 of a file, read in 1 MB pieces.
    fn sha256(p: &Path) -> Result<String, String> {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        let mut f = std::fs::File::open(p).map_err(|e| e.to_string())?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn hashes() {
            let p = std::env::temp_dir().join(format!("cc-monitor-sha-{}.txt", std::process::id()));
            std::fs::write(&p, b"abc").unwrap();
            let sum = sha256(&p).unwrap();
            let _ = std::fs::remove_file(&p);
            assert_eq!(sum, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        }

        /// The model already downloaded must match the hash this version expects.
        /// `CC_MONITOR_WHISPER=<dir> cargo test --release -- --ignored model_matches`
        #[test]
        #[ignore]
        fn model_matches() {
            assert_eq!(sha256(&whisper_dir().join(MODEL)).unwrap(), MODEL_SHA256);
        }
    }

    fn find(dir: &Path, name: &str) -> Option<PathBuf> {
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(f) = find(&p, name) {
                    return Some(f);
                }
            } else if e.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
                return Some(p);
            }
        }
        None
    }
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get().saturating_sub(2).clamp(1, 16))
}

fn too_quiet(samples: &[i16]) -> bool {
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    peak < 600 // ~ -35 dBFS
}

fn wav_bytes(samples: &[i16]) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + data as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&1u16.to_le_bytes()); // mono
    b.extend_from_slice(&(RATE as u32).to_le_bytes());
    b.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        b.extend_from_slice(&s.to_le_bytes());
    }
    b
}

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}')
}

/// Join Whisper's lines, use full-width punctuation next to Chinese, and drop the
/// stock phrases it produces from silence or noise.
fn tidy(raw: &str) -> String {
    let joined: String = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("");
    let chars: Vec<char> = joined.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let near_cjk = i.checked_sub(1).and_then(|j| chars.get(j)).is_some_and(|&p| is_cjk(p))
            || chars.get(i + 1).is_some_and(|&n| is_cjk(n));
        out.push(match (c, near_cjk) {
            (',', true) => '，',
            ('?', true) => '？',
            ('!', true) => '！',
            (':', true) => '：',
            (';', true) => '；',
            _ => c,
        });
    }
    const NOISE: [&str; 5] = ["[BLANK_AUDIO]", "字幕", "点赞", "订阅", "谢谢观看"];
    if NOISE.iter().any(|n| out.contains(n)) && out.chars().count() < 40 {
        return String::new();
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs whisper and a 16 kHz mono PCM16 WAV of speech:
    /// `CC_MONITOR_WHISPER=<dir> CC_MONITOR_WAV=<file> cargo test -- --ignored transcribes`
    #[tokio::test]
    #[ignore]
    async fn transcribes_without_temp_files() {
        let wav = std::fs::read(std::env::var("CC_MONITOR_WAV").expect("CC_MONITOR_WAV")).unwrap();
        let samples: Vec<i16> = wav[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let text = transcribe(samples).await;
        println!("{text:?}");
        assert!(text.is_ok_and(|t| !t.is_empty()));
    }

    #[test]
    fn tidies_whisper_output() {
        assert_eq!(tidy("帮我把孔加深,然后导出。\n"), "帮我把孔加深，然后导出。");
        assert_eq!(tidy("run cargo test, please"), "run cargo test, please");
        assert_eq!(tidy("[BLANK_AUDIO]"), "");
        assert_eq!(tidy("请不吝点赞 订阅 转发"), "");
    }
}
