//! Session and usage state, fed by Claude Code hook / statusLine JSON.
use chrono::{DateTime, Local, TimeZone};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    // Order = display priority (attention first).
    NeedsPermission,
    WaitingInput,
    Working,
    Done,
    Idle,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::NeedsPermission => "等待批准",
            Phase::WaitingInput => "等待输入",
            Phase::Working => "运行中",
            Phase::Done => "已完成",
            Phase::Idle => "空闲",
        }
    }
    /// States that deserve an immediate screen update.
    pub fn is_attention(self) -> bool {
        matches!(self, Phase::NeedsPermission | Phase::WaitingInput | Phase::Done)
    }
}

#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub phase: Phase,
    /// When the current phase started.
    pub since: DateTime<Local>,
    pub last_event: DateTime<Local>,
    pub tool: Option<String>,
    /// Claude Code process, once seen in ~/.claude/sessions; lets us drop sessions whose window closed.
    pub pid: Option<u32>,
    /// Session transcript (JSON lines) for the conversation view.
    pub transcript: Option<String>,
}

impl Session {
    /// Idle and never used: VS Code opens one with every window. It has no transcript on
    /// disk until the first prompt, at which point it turns into a working session.
    pub fn is_blank(&self) -> bool {
        self.phase == Phase::Idle && !self.transcript.as_deref().is_some_and(|p| std::path::Path::new(p).exists())
    }

    pub fn project(&self) -> String {
        let p = self.cwd.trim_end_matches(['/', '\\']);
        p.rsplit(['/', '\\']).next().unwrap_or(p).to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub used_pct: f64,
    pub resets_at: Option<DateTime<Local>>,
}

#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
    pub updated: Option<DateTime<Local>>,
}

/// Battery, charging and Wi-Fi as the connected device last reported (device.rs asks once a
/// minute). Each part is None when the device couldn't tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub battery: Option<u8>,
    pub charging: Option<bool>,
    /// dBm, e.g. -61.
    pub rssi: Option<i8>,
}

/// The signed-in Claude account, from `oauthAccount` in ~/.claude.json.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    /// "Max 5x", "Pro", ...
    pub plan: String,
    pub email: String,
}

impl Account {
    pub fn load() -> Option<Self> {
        let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).ok()?;
        let text = std::fs::read_to_string(std::path::Path::new(&home).join(".claude.json")).ok()?;
        Self::parse(&serde_json::from_str(&text).ok()?)
    }

    fn parse(v: &Value) -> Option<Self> {
        let o = v.get("oauthAccount")?;
        let tier = o.get("organizationRateLimitTier").and_then(Value::as_str);
        let kind = o.get("organizationType").and_then(Value::as_str);
        Some(Self {
            plan: plan_name(tier.or(kind)?),
            email: o.get("emailAddress").and_then(Value::as_str).unwrap_or_default().to_string(),
        })
    }
}

/// "default_claude_max_5x" -> "Max 5x", "claude_pro" -> "Pro".
fn plan_name(raw: &str) -> String {
    let s = raw.rsplit_once("claude_").map_or(raw, |(_, rest)| rest);
    let mut words = s.split('_').filter(|w| !w.is_empty());
    let Some(first) = words.next() else { return raw.to_string() };
    let mut out: String = first.chars().take(1).flat_map(char::to_uppercase).chain(first.chars().skip(1)).collect();
    for w in words {
        out.push(' ');
        out.push_str(w);
    }
    out
}

/// Push-to-talk: hold Confirm on the device, speak, check the text, send it to a session.
#[derive(Clone, Debug, PartialEq)]
pub enum VoiceStage {
    Listening,
    Transcribing,
    /// Recognised text waiting for OK (send) / up (cancel) / down (other session).
    Confirm(String),
    Sending,
    /// The list-page assistant's answer; stays until a key is pressed.
    Reply(String),
    /// Outcome shown briefly, then the screen goes back.
    Done { ok: bool, msg: String },
}

#[derive(Clone, Debug)]
pub struct Voice {
    pub stage: VoiceStage,
    /// Session the text goes to.
    pub target: Option<String>,
    pub since: DateTime<Local>,
}

/// One AskUserQuestion question, answered on the device.
#[derive(Clone, Debug)]
pub struct Question {
    pub text: String,
    pub options: Vec<String>,
}

/// One way to answer an ordinary permission request, as VS Code's own prompt offers them.
#[derive(Clone, Debug)]
pub struct Choice {
    pub label: String,
    /// The hook's decision; None = leave it to the prompt on the computer.
    pub decision: Option<Value>,
}

/// A PermissionRequest hook waiting for an answer from the device.
#[derive(Clone, Debug)]
pub struct PermPrompt {
    pub id: u64,
    pub session: String,
    pub tool: String,
    pub detail: String,
    pub since: DateTime<Local>,
    /// The tool's input, echoed back (with answers) when a question is answered.
    pub input: Value,
    /// AskUserQuestion: its questions, asked one at a time. Empty for ordinary tools.
    pub questions: Vec<Question>,
    /// Ordinary tools: allow once, each "allow and remember" Claude Code suggests, deny,
    /// decide on the computer. Empty for questions.
    pub choices: Vec<Choice>,
    /// Current question (or choice), highlighted option (options.len() = "answer on the
    /// computer"), and the labels picked so far.
    pub step: usize,
    pub cursor: usize,
    pub answers: Vec<String>,
}

impl PermPrompt {
    pub fn new(id: u64, hook: &Value, since: DateTime<Local>) -> Self {
        let s = |k: &str| hook.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let input = hook.get("tool_input").cloned().unwrap_or(Value::Null);
        let tool = s("tool_name");
        let questions = if tool == "AskUserQuestion" { questions_of(&input) } else { Vec::new() };
        let choices = if questions.is_empty() { choices_of(hook) } else { Vec::new() };
        Self {
            id,
            session: s("session_id"),
            detail: describe_tool(&input),
            tool,
            since,
            input,
            questions,
            choices,
            step: 0,
            cursor: 0,
            answers: Vec::new(),
        }
    }
}

/// The answers for an ordinary tool. Claude Code's `permission_suggestions` are the "allow
/// and don't ask again" options of its own prompt; echoing one back as `updatedPermissions`
/// applies it, exactly as picking it there would.
fn choices_of(hook: &Value) -> Vec<Choice> {
    let allow = |extra: Option<&Value>| {
        let mut d = serde_json::json!({"behavior": "allow"});
        if let Some(s) = extra {
            d["updatedPermissions"] = Value::Array(vec![s.clone()]);
        }
        Some(d)
    };
    let mut out = vec![Choice { label: "允许".into(), decision: allow(None) }];
    for s in hook.get("permission_suggestions").and_then(Value::as_array).into_iter().flatten() {
        if let Some(label) = describe_suggestion(s) {
            out.push(Choice { label, decision: allow(Some(s)) });
        }
    }
    out.push(Choice {
        label: "拒绝".into(),
        decision: Some(serde_json::json!({"behavior": "deny", "message": "用户在桌面设备上拒绝了这个操作"})),
    });
    out.push(Choice { label: "在电脑上决定".into(), decision: None });
    out
}

/// A permission update in words, or None for one that should not be offered from the device.
fn describe_suggestion(s: &Value) -> Option<String> {
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let scope = match str_of(s, "destination").as_str() {
        "session" => "本会话",
        "localSettings" => "本工程，仅本机",
        "projectSettings" => "本工程",
        "userSettings" => "所有工程",
        "cliArg" => "这次运行",
        _ => "",
    };
    let scope = if scope.is_empty() { String::new() } else { format!("（{scope}）") };
    match str_of(s, "type").as_str() {
        // Only rules that allow: a device answer should never add deny or ask rules.
        "addRules" if str_of(s, "behavior") == "allow" => {
            let rules: Vec<String> = s
                .get("rules")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|r| match r.get("ruleContent").and_then(Value::as_str) {
                    Some(c) if !c.is_empty() => format!("{}({c})", str_of(r, "toolName")),
                    _ => str_of(r, "toolName"),
                })
                .collect();
            (!rules.is_empty()).then(|| format!("允许，以后不再问 {}{scope}", rules.join("、")))
        }
        "setMode" => Some(match str_of(s, "mode").as_str() {
            "acceptEdits" => format!("允许，并自动接受编辑{scope}"),
            m => format!("允许，并切换到 {m} 模式{scope}"),
        }),
        "addDirectories" => {
            let dirs: Vec<&str> = s.get("directories").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            (!dirs.is_empty()).then(|| format!("允许，并可访问 {}{scope}", dirs.join("、")))
        }
        _ => None,
    }
}

fn questions_of(input: &Value) -> Vec<Question> {
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    input
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|q| Question {
            text: str_of(q, "question"),
            options: q.get("options").and_then(Value::as_array).into_iter().flatten().map(|o| str_of(o, "label")).collect(),
        })
        .collect()
}

/// What a tool call is about to do, for the approval screen: its main argument, or its
/// text fields one per line (never raw JSON).
pub fn describe_tool(input: &Value) -> String {
    for k in ["command", "file_path", "url", "pattern", "query", "plan", "description", "prompt", "skill"] {
        if let Some(v) = input.get(k).and_then(Value::as_str) {
            return v.to_string();
        }
    }
    let Some(o) = input.as_object() else { return String::new() };
    o.iter()
        .filter_map(|(k, v)| Some(format!("{k}: {}", v.as_str()?.lines().next()?)))
        .take(8)
        .collect::<Vec<_>>()
        .join("\n")
}


/// Lines on one page of the landscape conversation view (until the renderer reports).
pub const PAGE_LINES: usize = 15;

#[derive(Default)]
pub struct State {
    pub sessions: HashMap<String, Session>,
    pub usage: Usage,
    pub account: Option<Account>,
    pub voice: Option<Voice>,
    /// Permission requests the device can answer, oldest first.
    pub perms: Vec<PermPrompt>,
    /// Session picked with the up/down keys (None = plain overview).
    pub selected: Option<String>,
    /// Detail page of the selected session is open.
    pub detail: bool,
    /// Conversation view: first line shown, when paged back. None = follow the newest page,
    /// so new replies come into view by themselves. A line offset (not a page number) keeps
    /// the page still while new lines arrive below it.
    pub scroll: Option<usize>,
    /// Lines in the open conversation view, as last rendered (up/down need it).
    pub conv_lines: usize,
    /// Lines per page of the conversation view, as last rendered (0 = not yet: PAGE_LINES).
    pub page_lines: usize,
    /// Conversation view: what was on screen before the latest new content, so that content
    /// can be told apart (drawn bold) until the next batch arrives.
    pub seen: Option<Seen>,
    /// Last hook event from any session; drives how often usage is polled.
    pub last_activity: Option<DateTime<Local>>,
    /// The device's own status, while one is connected.
    pub device: Option<DeviceInfo>,
}

/// See `State::seen`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub id: String,
    /// End of the visible conversation when last drawn.
    pub end: u64,
    /// Items from here on are new.
    pub from: u64,
}

/// What an incoming event changed, so the pusher knows how urgent a refresh is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Change {
    #[default]
    None,
    Normal,
    Urgent,
}

impl Change {
    pub fn max(self, o: Change) -> Change {
        use Change::*;
        match (self, o) {
            (Urgent, _) | (_, Urgent) => Urgent,
            (Normal, _) | (_, Normal) => Normal,
            _ => None,
        }
    }
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(str::to_string)
}

impl State {
    pub fn apply_hook(&mut self, v: &Value, now: DateTime<Local>) -> Change {
        let Some(event) = s(v, "hook_event_name") else { return Change::None };
        let Some(id) = s(v, "session_id") else { return Change::None };
        self.last_activity = Some(now);

        if event == "SessionEnd" {
            return if self.sessions.remove(&id).is_some() { Change::Normal } else { Change::None };
        }

        let is_new = !self.sessions.contains_key(&id);
        let sess = self.sessions.entry(id.clone()).or_insert_with(|| Session {
            id: id.clone(),
            // `cwd` follows `cd` inside the session; the transcript records where it started.
            cwd: s(v, "transcript_path")
                .and_then(|p| start_cwd(&p))
                .or_else(|| s(v, "cwd"))
                .unwrap_or_default(),
            title: None,
            phase: Phase::Idle,
            since: now,
            last_event: now,
            tool: None,
            pid: None,
            transcript: None,
        });
        if let Some(t) = s(v, "transcript_path") {
            sess.transcript = Some(t);
        }
        if sess.cwd.is_empty() {
            sess.cwd = s(v, "cwd").unwrap_or_default();
        }
        if let Some(t) = s(v, "session_title") {
            sess.title = Some(t);
        }
        sess.last_event = now;
        let before = (sess.phase, sess.tool.clone());

        let next = match event.as_str() {
            "SessionStart" => Some(Phase::Idle),
            "UserPromptSubmit" => {
                sess.tool = None;
                Some(Phase::Working)
            }
            "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "SubagentStart" | "SubagentStop" => {
                if event == "PreToolUse" {
                    sess.tool = s(v, "tool_name");
                }
                Some(Phase::Working)
            }
            "PermissionRequest" => {
                sess.tool = s(v, "tool_name").or(sess.tool.take());
                Some(Phase::NeedsPermission)
            }
            "Notification" => notification_phase(v),
            "Stop" | "StopFailure" => {
                sess.tool = None;
                Some(Phase::Done)
            }
            _ => None,
        };

        if let Some(p) = next {
            if p != sess.phase {
                sess.phase = p;
                sess.since = now;
            }
        }
        if (is_new || sess.phase != before.0) && sess.phase.is_attention() {
            Change::Urgent
        } else if is_new {
            Change::Normal
        } else if (sess.phase, sess.tool.clone()) == before {
            Change::None
        } else if sess.phase != before.0 && sess.phase.is_attention() {
            Change::Urgent
        } else {
            Change::Normal
        }
    }

    pub fn apply_statusline(&mut self, v: &Value, now: DateTime<Local>) -> Change {
        let Some(rl) = v.get("rate_limits") else { return Change::None };
        let win = |k: &str| {
            let w = rl.get(k)?;
            Some(Window {
                used_pct: w.get("used_percentage")?.as_f64()?,
                resets_at: w
                    .get("resets_at")
                    .and_then(Value::as_i64)
                    .and_then(|t| Local.timestamp_opt(t, 0).single()),
            })
        };
        let (f, d) = (win("five_hour"), win("seven_day"));
        // Keep the last known value when a window is temporarily absent.
        let changed = |old: &Option<Window>, new: &Option<Window>| match (old, new) {
            (_, None) => false,
            (Some(a), Some(b)) => a.used_pct.round() != b.used_pct.round() || a.resets_at != b.resets_at,
            (None, Some(_)) => true,
        };
        let c = changed(&self.usage.five_hour, &f) || changed(&self.usage.seven_day, &d);
        if f.is_some() {
            self.usage.five_hour = f;
        }
        if d.is_some() {
            self.usage.seven_day = d;
        }
        if f.is_some() || d.is_some() {
            self.usage.updated = Some(now);
        }
        if c { Change::Normal } else { Change::None }
    }

    /// Sync with the live-session registry: add running sessions we haven't heard from
    /// (e.g. after a monitor restart) and drop sessions whose Claude process has exited.
    pub fn reconcile(&mut self, live: &[crate::registry::Entry], now: DateTime<Local>) -> Change {
        let mut change = Change::None;
        for e in live {
            match self.sessions.get_mut(&e.session_id) {
                Some(s) => s.pid = Some(e.pid),
                None => {
                    let phase = if e.status == "busy" {
                        Phase::Working
                    } else if transcript_for(&e.cwd, &e.session_id).is_some() {
                        Phase::Done
                    } else {
                        Phase::Idle
                    };
                    let since = e.status_since.unwrap_or(now);
                    self.sessions.insert(
                        e.session_id.clone(),
                        Session {
                            id: e.session_id.clone(),
                            cwd: e.cwd.clone(),
                            title: None,
                            phase,
                            since,
                            last_event: since,
                            tool: None,
                            pid: Some(e.pid),
                            transcript: transcript_for(&e.cwd, &e.session_id),
                        },
                    );
                    change = Change::Normal;
                }
            }
        }
        let n = self.sessions.len();
        self.sessions
            .retain(|_, s| s.pid.is_none_or(|p| live.iter().any(|e| e.pid == p && e.session_id == s.id)));
        if self.sessions.len() != n {
            change = Change::Normal;
        }
        // The list's second line: the session's AI title (or last prompt) from its transcript.
        for s in self.sessions.values_mut() {
            let Some(t) = s.transcript.as_deref().and_then(crate::transcript::title) else { continue };
            if s.title.as_ref() != Some(&t) {
                s.title = Some(t);
                change = Change::Normal;
            }
        }
        change
    }

    /// Drop sessions nobody has touched for a long time (closed windows never send SessionEnd).
    pub fn prune(&mut self, now: DateTime<Local>) -> Change {
        let n = self.sessions.len();
        self.sessions.retain(|_, s| {
            let idle = now - s.last_event;
            match s.phase {
                Phase::Working | Phase::NeedsPermission => idle < chrono::Duration::hours(2),
                _ => idle < chrono::Duration::hours(8),
            }
        });
        if self.sessions.len() != n { Change::Normal } else { Change::None }
    }

    /// Sessions in display order.
    /// Sessions to show, attention first. Blank sessions (see `Session::is_blank`) are left out.
    pub fn ordered(&self) -> Vec<&Session> {
        let mut v: Vec<&Session> = self.sessions.values().filter(|s| !s.is_blank()).collect();
        // By state (waiting on you first), then newest first within a state: when each session
        // entered its current state, the time shown on the row.
        v.sort_by(|a, b| {
            a.phase
                .cmp(&b.phase)
                .then_with(|| b.since.cmp(&a.since))
                .then_with(|| a.project().to_lowercase().cmp(&b.project().to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        v
    }

    /// Up/down: move the selection through the display order (wrapping). OK: open/close details.
    pub fn key(&mut self, k: &str) {
        let ids: Vec<String> = self.ordered().iter().map(|s| s.id.clone()).collect();
        if ids.is_empty() {
            self.selected = None;
            self.detail = false;
            return;
        }
        let cur = self.selected.as_ref().and_then(|id| ids.iter().position(|x| x == id));
        if self.detail && cur.is_some() {
            // Conversation view: up = older, down = newer, OK = back to the list.
            let page = if self.page_lines == 0 { PAGE_LINES } else { self.page_lines };
            match k {
                "up" if self.conv_lines > page => {
                    let cur = self.scroll.unwrap_or(self.conv_lines - page);
                    self.scroll = Some(cur.saturating_sub(page));
                }
                // Reaching the newest page switches back to following new replies.
                "down" => self.scroll = self.scroll.map(|s| s + page).filter(|s| s + page < self.conv_lines),
                "ok" => {
                    self.detail = false;
                    self.scroll = None;
                }
                _ => {}
            }
            return;
        }
        self.scroll = None;
        let n = ids.len();
        match k {
            "up" => {
                self.selected = Some(ids[cur.map_or(n - 1, |i| (i + n - 1) % n)].clone());
                self.detail = false;
            }
            "down" => {
                self.selected = Some(ids[cur.map_or(0, |i| (i + 1) % n)].clone());
                self.detail = false;
            }
            "ok" => match cur {
                Some(_) => self.detail = true,
                None => self.selected = Some(ids[0].clone()),
            },
            _ => {}
        }
    }

    /// Where a voice message goes by default: the session whose conversation is open;
    /// anywhere else (the list) it goes to the assistant, never into a session by surprise.
    pub fn voice_target(&self) -> Option<String> {
        let open = self.selected.clone().filter(|id| self.detail && self.sessions.contains_key(id));
        Some(open.unwrap_or_else(|| crate::assistant::ID.to_string()))
    }

    /// The target after `cur`: the assistant, then the sessions in display order (wrapping).
    pub fn next_target(&self, cur: Option<&str>) -> Option<String> {
        let ids: Vec<&str> =
            std::iter::once(crate::assistant::ID).chain(self.ordered().iter().map(|s| s.id.as_str())).collect();
        let i = cur.and_then(|c| ids.iter().position(|x| *x == c));
        let next = i.map_or(0, |i| (i + 1) % ids.len().max(1));
        ids.get(next).map(|s| s.to_string())
    }

    /// After a period without key presses. The conversation view stays open (it follows the
    /// session live) but jumps back to the newest lines; a bare selection in the list is cleared.
    /// Transcript offset from which the conversation of `id` counts as new, given that
    /// what is visible now ends at `end`. Opening a conversation shows nothing as new.
    pub fn new_from(&self, id: &str, end: u64) -> u64 {
        match &self.seen {
            Some(s) if s.id == id && end > s.end => s.end,
            Some(s) if s.id == id => s.from,
            _ => end,
        }
    }

    /// After drawing the conversation of `id` up to `end`: move the boundary if something new came.
    pub fn note_seen(&mut self, id: &str, end: u64) {
        let from = self.new_from(id, end);
        self.seen = Some(Seen { id: id.to_string(), end, from });
    }

    pub fn clear_selection(&mut self) -> bool {
        let open = self.selected.as_ref().is_some_and(|id| self.sessions.contains_key(id));
        if self.detail && open {
            let had = self.scroll.is_some();
            self.scroll = None;
            return had;
        }
        let had = self.selected.is_some() || self.detail;
        self.selected = None;
        self.detail = false;
        self.scroll = None;
        had
    }

    /// One-line text for the terminal status line.
    pub fn statusline_text(&self) -> String {
        let f = |w: &Option<Window>| w.map(|w| format!("{:.0}%", w.used_pct)).unwrap_or("-".into());
        format!("5h {} · 7d {}", f(&self.usage.five_hour), f(&self.usage.seven_day))
    }
}

/// Non-empty transcript at `~/.claude/projects/<cwd with non-alphanumerics as '-'>/<id>.jsonl`.
fn transcript_for(cwd: &str, id: &str) -> Option<String> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let dir: String = cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let p = std::path::Path::new(&home).join(".claude").join("projects").join(dir).join(format!("{id}.jsonl"));
    std::fs::metadata(&p).is_ok_and(|m| m.len() > 0).then(|| p.to_string_lossy().into_owned())
}

/// First `cwd` recorded in a session transcript (JSON lines), i.e. the project root.
fn start_cwd(path: &str) -> Option<String> {
    use std::io::BufRead;
    let f = std::fs::File::open(path).ok()?;
    std::io::BufReader::new(f)
        .lines()
        .take(50)
        .map_while(Result::ok)
        .find_map(|l| serde_json::from_str::<Value>(&l).ok().and_then(|v| s(&v, "cwd")))
}

/// Field names are not fully documented; accept both the typed field and message text.
fn notification_phase(v: &Value) -> Option<Phase> {
    let kind = s(v, "notification_type").or_else(|| s(v, "type")).unwrap_or_default();
    let msg = s(v, "message").unwrap_or_default().to_lowercase();
    if kind.contains("permission") || msg.contains("permission") {
        Some(Phase::NeedsPermission)
    } else if kind.contains("idle") || msg.contains("waiting for your input") {
        // Sent a minute after Claude finishes ("Claude is waiting for your input"): nothing
        // was asked, the session is simply done. Marking it "输入" put a finished session at the
        // top as waiting, with nothing to answer on the device.
        None
    } else if kind.contains("needs_input") || kind.contains("elicitation_dialog") {
        // A form (an MCP server asking for input): to be filled in on the computer.
        Some(Phase::WaitingInput)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idle_notification_after_stop_stays_done() {
        let mut st = State::default();
        let t = Local::now();
        let ev = |e: &str| json!({"hook_event_name": e, "session_id": "a", "cwd": "C:\\src\\proj"});
        st.apply_hook(&ev("UserPromptSubmit"), t);
        st.apply_hook(&ev("Stop"), t);
        let idle = json!({"hook_event_name": "Notification", "session_id": "a", "notification_type": "idle_prompt",
                          "message": "Claude is waiting for your input"});
        st.apply_hook(&idle, t);
        assert_eq!(st.sessions["a"].phase, Phase::Done);
        let form = json!({"hook_event_name": "Notification", "session_id": "a", "notification_type": "elicitation_dialog"});
        st.apply_hook(&form, t);
        assert_eq!(st.sessions["a"].phase, Phase::WaitingInput);
    }

    #[test]
    fn lifecycle() {
        let mut st = State::default();
        let t = Local::now();
        let ev = |e: &str| json!({"hook_event_name": e, "session_id": "a", "cwd": "C:\\src\\proj", "tool_name": "Bash"});
        assert_eq!(st.apply_hook(&ev("SessionStart"), t), Change::Normal);
        assert_eq!(st.apply_hook(&ev("UserPromptSubmit"), t), Change::Normal);
        assert_eq!(st.apply_hook(&ev("PreToolUse"), t), Change::Normal);
        assert_eq!(st.apply_hook(&ev("PreToolUse"), t), Change::None);
        assert_eq!(st.apply_hook(&ev("PermissionRequest"), t), Change::Urgent);
        assert_eq!(st.sessions["a"].phase, Phase::NeedsPermission);
        assert_eq!(st.apply_hook(&ev("PostToolUse"), t), Change::Normal);
        assert_eq!(st.apply_hook(&ev("Stop"), t), Change::Urgent);
        assert_eq!(st.sessions["a"].project(), "proj");
        assert_eq!(st.apply_hook(&ev("SessionEnd"), t), Change::Normal);
        assert!(st.sessions.is_empty());
    }

    #[test]
    fn keys_move_selection_and_toggle_detail() {
        let mut st = State::default();
        let t = Local::now();
        for (id, e) in [("a", "Stop"), ("b", "PermissionRequest"), ("c", "UserPromptSubmit")] {
            st.apply_hook(&json!({"hook_event_name": e, "session_id": id, "cwd": format!("C:/{id}")}), t);
        }
        // display order: b (needs permission), c (working), a (done)
        st.key("down");
        assert_eq!(st.selected.as_deref(), Some("b"));
        st.key("up");
        assert_eq!(st.selected.as_deref(), Some("a"));
        st.key("ok");
        assert!(st.detail);
        st.conv_lines = 40; // as the renderer would report
        st.key("up"); // newest page shows 25..40, one page back starts at 10
        assert_eq!((st.scroll, st.selected.as_deref()), (Some(10), Some("a")));
        st.key("up");
        st.key("up");
        assert_eq!(st.scroll, Some(0));
        st.key("down");
        assert_eq!(st.scroll, Some(15));
        st.key("down"); // onto the newest page: follow again
        assert_eq!(st.scroll, None);
        st.key("ok");
        assert!(!st.detail);
        st.apply_hook(&json!({"hook_event_name": "SessionEnd", "session_id": "a"}), t);
        st.key("down");
        assert_eq!(st.selected.as_deref(), Some("b"));
        assert!(st.clear_selection());
        assert!(st.selected.is_none());
    }

    #[test]
    fn blank_sessions_are_hidden_until_used() {
        let t = Local::now();
        let mut st = State::default();
        st.apply_hook(&json!({"hook_event_name": "SessionStart", "session_id": "a", "cwd": "C:/x",
                              "transcript_path": "C:/nowhere/a.jsonl"}), t);
        assert!(st.ordered().is_empty());
        st.apply_hook(&json!({"hook_event_name": "UserPromptSubmit", "session_id": "a"}), t);
        assert_eq!(st.ordered().len(), 1);
    }

    #[test]
    fn permission_choices_follow_the_suggestions() {
        let hook = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": {"command": "npm test"},
            "permission_suggestions": [
                {"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "npm test:*"}], "behavior": "allow", "destination": "localSettings"},
                {"type": "setMode", "mode": "acceptEdits", "destination": "session"},
                {"type": "addRules", "rules": [{"toolName": "Bash"}], "behavior": "deny", "destination": "session"},
                {"type": "addDirectories", "directories": ["C:/work"], "destination": "session"}
            ]
        });
        let p = PermPrompt::new(1, &hook, Local::now());
        let labels: Vec<&str> = p.choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "允许",
                "允许，以后不再问 Bash(npm test:*)（本工程，仅本机）",
                "允许，并自动接受编辑（本会话）",
                "允许，并可访问 C:/work（本会话）",
                "拒绝",
                "在电脑上决定"
            ]
        );
        assert_eq!(p.choices[0].decision, Some(serde_json::json!({"behavior": "allow"})));
        let d = p.choices[1].decision.as_ref().unwrap();
        assert_eq!(d["updatedPermissions"][0]["rules"][0]["ruleContent"], "npm test:*");
        assert_eq!(p.choices[4].decision.as_ref().unwrap()["behavior"], "deny");
        assert!(p.choices[5].decision.is_none());
        // No suggestions: allow, deny, computer. Questions get no choices.
        let plain = PermPrompt::new(2, &serde_json::json!({"tool_name": "Read", "tool_input": {}}), Local::now());
        assert_eq!(plain.choices.len(), 3);
        let q = PermPrompt::new(3, &serde_json::json!({"tool_name": "AskUserQuestion", "tool_input": {"questions": [{"question": "x", "options": [{"label": "a"}]}]}}), Local::now());
        assert!(q.choices.is_empty());
    }

    #[test]
    fn new_content_stays_marked_until_the_next_batch() {
        let mut st = State::default();
        // Opening shows nothing as new.
        assert_eq!(st.new_from("a", 100), 100);
        st.note_seen("a", 100);
        // Redrawn without anything new: still nothing.
        st.note_seen("a", 100);
        assert_eq!(st.new_from("a", 100), 100);
        // Something arrives: everything after 100 is new, and stays new on redraws.
        assert_eq!(st.new_from("a", 180), 100);
        st.note_seen("a", 180);
        st.note_seen("a", 180);
        assert_eq!(st.new_from("a", 180), 100);
        // The next batch replaces it.
        st.note_seen("a", 250);
        assert_eq!(st.new_from("a", 250), 180);
        // Another session starts fresh.
        assert_eq!(st.new_from("b", 50), 50);
    }

    #[test]
    fn plan_names() {
        assert_eq!(plan_name("default_claude_max_5x"), "Max 5x");
        assert_eq!(plan_name("default_claude_max_20x"), "Max 20x");
        assert_eq!(plan_name("claude_pro"), "Pro");
        assert_eq!(plan_name("enterprise"), "Enterprise");
        let a = Account::parse(&json!({"oauthAccount": {"organizationType": "claude_max",
            "organizationRateLimitTier": "default_claude_max_5x", "emailAddress": "a@b.c"}}));
        assert_eq!(a, Some(Account { plan: "Max 5x".into(), email: "a@b.c".into() }));
    }

    #[test]
    fn usage_keeps_last_known_window() {
        let mut st = State::default();
        let t = Local::now();
        let v = json!({"rate_limits": {"five_hour": {"used_percentage": 31.6, "resets_at": 1_800_000_000},
                                       "seven_day": {"used_percentage": 12.0, "resets_at": 1_800_100_000}}});
        assert_eq!(st.apply_statusline(&v, t), Change::Normal);
        assert_eq!(st.apply_statusline(&v, t), Change::None);
        let partial = json!({"rate_limits": {"five_hour": {"used_percentage": 40.0, "resets_at": 1_800_000_000}}});
        assert_eq!(st.apply_statusline(&partial, t), Change::Normal);
        assert_eq!(st.usage.seven_day.unwrap().used_pct, 12.0);
        assert_eq!(st.statusline_text(), "5h 40% · 7d 12%");
    }
}
